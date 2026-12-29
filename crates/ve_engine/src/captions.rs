//! Caption files: SubRip (`.srt`) and WebVTT (`.vtt`), read and written.
//!
//! Reading is forgiving, because the files are: missing numbers, blank lines
//! inside a caption, Windows line ends and old encodings are all common.
//! Markup (italics, colours, fonts) is dropped — a caption's look is its
//! track's — but a caption placed at the top or middle of the picture (so as
//! not to cover a sign, say) keeps its place.

use thiserror::Error;
pub use ve_command::captions::{cues, within, Cue};
use ve_model::CaptionPlace;
use ve_time::{Time, TimeRange, TICKS_PER_SECOND};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionFormat {
    Srt,
    Vtt,
}

impl CaptionFormat {
    pub const ALL: [CaptionFormat; 2] = [CaptionFormat::Srt, CaptionFormat::Vtt];

    pub fn label(self) -> &'static str {
        match self {
            CaptionFormat::Srt => "SubRip (SRT)",
            CaptionFormat::Vtt => "WebVTT (VTT)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            CaptionFormat::Srt => "srt",
            CaptionFormat::Vtt => "vtt",
        }
    }

    /// The format of a file called `name`, if it is a caption file.
    pub fn of_file(name: &str) -> Option<CaptionFormat> {
        let (_, ext) = name.rsplit_once('.')?;
        CaptionFormat::ALL.into_iter().find(|f| ext.eq_ignore_ascii_case(f.extension()))
    }
}

#[derive(Debug, Error, PartialEq)]
pub enum CaptionError {
    #[error("no captions found in it")]
    Empty,
    #[error("too large to be a caption file")]
    TooLarge,
}

/// No caption file is this long; a film's is a hundred kilobytes.
pub const MAX_BYTES: u64 = 32 << 20;

/// A caption file's text, whatever it was saved as: UTF-8 or UTF-16, or —
/// when it is neither — the Western European code page old tools wrote.
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = |b: &[u8], unit: fn([u8; 2]) -> u16| String::from_utf16_lossy(&b.as_chunks::<2>().0.iter().map(|c| unit(*c)).collect::<Vec<_>>());
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => match std::str::from_utf8(bytes) {
            Ok(s) => s.into(),
            Err(_) => bytes.iter().map(|b| windows_1252(*b)).collect(),
        },
    }
}

fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[b as usize - 0x80],
        _ => b as char,
    }
}

/// The captions in `text`, in file order (they may overlap: see
/// [`ve_command::captions::tidy`]).
pub fn parse(text: &str, format: CaptionFormat) -> Result<Vec<Cue>, CaptionError> {
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let timings: Vec<(usize, TimeRange, &str)> = lines.iter().enumerate().filter_map(|(i, l)| timing(l).map(|(r, rest)| (i, r, rest))).collect();
    let mut out = Vec::new();
    for (n, &(at, range, settings)) in timings.iter().enumerate() {
        let next = timings.get(n + 1).map(|t| t.0);
        let mut body = &lines[at + 1..next.unwrap_or(lines.len())];
        match format {
            // Up to the next caption's number: a blank line inside the text
            // is part of it.
            CaptionFormat::Srt => {
                if let (Some(_), [rest @ .., last]) = (next, body) {
                    let number = !last.trim().is_empty() && last.trim().chars().all(|c| c.is_ascii_digit());
                    if number && rest.last().is_none_or(|l| l.trim().is_empty()) {
                        body = rest;
                    }
                }
            }
            // Up to the first blank line: notes and styles may follow.
            CaptionFormat::Vtt => body = &body[..body.iter().position(|l| l.trim().is_empty()).unwrap_or(body.len())],
        }
        let (text, tagged) = plain(&body.join("\n"), format);
        let text = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n");
        if text.is_empty() || range.is_empty() {
            continue;
        }
        let place = tagged.or_else(|| (format == CaptionFormat::Vtt).then(|| vtt_place(settings)).flatten());
        out.push(Cue { range, text, place });
    }
    if out.is_empty() { Err(CaptionError::Empty) } else { Ok(out) }
}

/// "00:01:02,500 --> 00:01:04,000 and settings".
fn timing(line: &str) -> Option<(TimeRange, &str)> {
    let (a, b) = line.split_once("-->")?;
    let b = b.trim_start();
    let (b, rest) = b.split_once(char::is_whitespace).unwrap_or((b, ""));
    Some((TimeRange::from_bounds(clock(a.trim())?, clock(b)?), rest))
}

/// "1:02:03,456", "02:03.456": hours are optional, and the comma may be a dot.
fn clock(s: &str) -> Option<Time> {
    let (whole, frac) = s.split_once([',', '.']).unwrap_or((s, ""));
    let mut secs: i64 = 0;
    let parts: Vec<&str> = whole.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    for p in parts {
        secs = secs.checked_mul(60)?.checked_add(i64::from(p.trim().parse::<u32>().ok()?))?;
    }
    // To the microsecond, in whole ticks.
    let frac = frac.trim();
    if !frac.chars().all(|c| c.is_ascii_digit()) || secs > 1_000_000 {
        return None;
    }
    let micros: i64 = format!("{:0<6.6}", frac).parse().ok()?;
    Some(Time(secs * TICKS_PER_SECOND + micros * (TICKS_PER_SECOND / 1_000_000)))
}

/// `s` without markup, and where its tags put it.
fn plain(s: &str, format: CaptionFormat) -> (String, Option<CaptionPlace>) {
    let mut out = String::with_capacity(s.len());
    let mut place = None;
    let mut rest = s;
    while let Some(i) = rest.find(['<', '{', '&']) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let tag = match rest.as_bytes()[0] {
            b'<' => rest.find('>').filter(|e| is_tag(&rest[1..*e], format)),
            // SubStation overrides, which players honour in SRT too.
            b'{' => rest.find('}').filter(|_| rest.starts_with("{\\")),
            _ => None,
        };
        if let Some(end) = tag {
            if let Some(n) = rest[..end].find("\\an").and_then(|k| rest[k + 3..end].chars().next()) {
                place = match n {
                    '7'..='9' => Some(CaptionPlace::Top),
                    '4'..='6' => Some(CaptionPlace::Middle),
                    _ => None,
                };
            }
            rest = &rest[end + 1..];
            continue;
        }
        const NAMED: [(&str, &str); 7] = [("&amp;", "&"), ("&lt;", "<"), ("&gt;", ">"), ("&nbsp;", "\u{a0}"), ("&quot;", "\""), ("&lrm;", ""), ("&rlm;", "")];
        match NAMED.iter().find(|(e, _)| format == CaptionFormat::Vtt && rest.starts_with(e)) {
            Some((e, c)) => {
                out.push_str(c);
                rest = &rest[e.len()..];
            }
            None => {
                out.push_str(&rest[..1]);
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    (out, place)
}

/// Whether `<inside>` is markup and not something somebody wrote ("<3").
fn is_tag(inside: &str, format: CaptionFormat) -> bool {
    if format == CaptionFormat::Vtt {
        return true; // a bare "<" is not allowed there
    }
    let name = inside.trim_start_matches('/').split([' ', '.', '=']).next().unwrap_or_default();
    ["i", "b", "u", "s", "font", "c", "v", "span", "ruby", "rt", "lang", "br"].iter().any(|t| name.eq_ignore_ascii_case(t))
}

/// Where a WebVTT caption's `line:` setting puts it.
fn vtt_place(settings: &str) -> Option<CaptionPlace> {
    let line = settings.split_whitespace().find_map(|s| s.strip_prefix("line:"))?.split(',').next()?;
    match line.strip_suffix('%') {
        Some(pct) => match pct.parse::<f32>().ok()? {
            p if p < 35.0 => Some(CaptionPlace::Top),
            p if p <= 65.0 => Some(CaptionPlace::Middle),
            _ => None,
        },
        // Lines counted from the top, or (negative) from the bottom.
        None => (0..5).contains(&line.parse::<i32>().ok()?).then_some(CaptionPlace::Top),
    }
}

/// `cues` as a file. `place` is where the track puts captions that do not
/// say; empty captions are left out.
pub fn write(cues: &[Cue], format: CaptionFormat, place: CaptionPlace) -> String {
    let mut out = String::new();
    if format == CaptionFormat::Vtt {
        out.push_str("WEBVTT\n\n");
    }
    let mut n = 0;
    for c in cues {
        let lines: Vec<&str> = c.text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if lines.is_empty() {
            continue;
        }
        n += 1;
        let text = lines.join("\n");
        // A caption shorter than a millisecond still shows for one.
        let (a, b) = (millis(c.range.start), millis(c.range.end()));
        let b = b.max(a + 1);
        let place = c.place.unwrap_or(place);
        match format {
            CaptionFormat::Srt => {
                let at = match place {
                    CaptionPlace::Bottom => "",
                    CaptionPlace::Middle => "{\\an5}",
                    CaptionPlace::Top => "{\\an8}",
                };
                out.push_str(&format!("{n}\n{} --> {}\n{at}{text}\n\n", stamp(a, ','), stamp(b, ',')));
            }
            CaptionFormat::Vtt => {
                let at = match place {
                    CaptionPlace::Bottom => "",
                    CaptionPlace::Middle => " line:50%",
                    CaptionPlace::Top => " line:5%",
                };
                let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                out.push_str(&format!("{} --> {}{at}\n{text}\n\n", stamp(a, '.'), stamp(b, '.')));
            }
        }
    }
    out
}

fn millis(t: Time) -> i64 {
    let per = TICKS_PER_SECOND / 1000;
    (t.ticks() + per / 2).div_euclid(per)
}

fn stamp(ms: i64, point: char) -> String {
    format!("{:02}:{:02}:{:02}{point}{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

/// The language a caption file's name gives, as in "film.en.srt" or
/// "film.pt-BR.srt"; empty when it gives none.
pub fn language_of(name: &str) -> String {
    /// ISO 639-1.
    const CODES: &str = "aa ab ae af ak am an ar as av ay az ba be bg bh bi bm bn bo br bs ca ce ch co cr cs cu cv cy da de dv dz ee el en eo es et eu fa ff fi fj fo fr fy ga gd gl gn gu gv ha he hi ho hr ht hu hy hz ia id ie ig ii ik io is it iu ja jv ka kg ki kj kk kl km kn ko kr ks ku kv kw ky la lb lg li ln lo lt lu lv mg mh mi mk ml mn mr ms mt my na nb nd ne ng nl nn no nr nv ny oc oj om or os pa pi pl ps pt qu rm rn ro ru rw sa sc sd se sg si sk sl sm sn so sq sr ss st su sv sw ta te tg th ti tk tl tn to tr ts tt tw ty ug uk ur uz ve vi vo wa wo xh yi yo za zh zu";
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    let Some((_, tag)) = stem.rsplit_once('.') else { return String::new() };
    let (code, region) = tag.split_once(['-', '_']).unwrap_or((tag, ""));
    let known = CODES.split(' ').any(|c| code.eq_ignore_ascii_case(c));
    if !known || region.len() > 4 || !region.chars().all(|c| c.is_ascii_alphanumeric()) {
        return String::new();
    }
    if region.is_empty() { code.to_lowercase() } else { format!("{}-{region}", code.to_lowercase()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(x: i64) -> Time {
        Time(x * (TICKS_PER_SECOND / 1000))
    }

    fn cue(a: i64, b: i64, text: &str) -> Cue {
        Cue { range: TimeRange::from_bounds(ms(a), ms(b)), text: text.into(), place: None }
    }

    #[test]
    fn srt_as_it_is_found() {
        // Windows line ends, a missing number, a blank line inside a
        // caption, markup, a heart, a caption that is only a number.
        let src = "1\r\n00:00:01,000 --> 00:00:02,500\r\n<i>Hello</i>, <font color=\"#fff\">world</font>\r\n- Hi <3\r\n\r\n00:00:03,000 --> 00:00:04,000 X1:10 X2:20\r\nNo number\r\n\r\nand a gap\r\n\r\n3\r\n01:00:05.5 --> 01:00:06,250\r\n{\\an8}{\\i1}Up here\r\n\r\n4\r\n01:00:07,000 --> 01:00:08,000\r\n42\r\n";
        let got = parse(src, CaptionFormat::Srt).unwrap();
        let top = Cue { place: Some(CaptionPlace::Top), ..cue(3_605_500, 3_606_250, "Up here") };
        assert_eq!(got, [cue(1000, 2500, "Hello, world\n- Hi <3"), cue(3000, 4000, "No number\nand a gap"), top, cue(3_607_000, 3_608_000, "42")]);
    }

    #[test]
    fn vtt_as_it_is_found() {
        let src = "WEBVTT - made by hand\n\nSTYLE\n::cue { color: red }\n\nNOTE not --> a caption\n\nintro\n00:01.000 --> 00:02.000 line:0 align:center\n<v Ann>Tom &amp; Jerry &lt;3</v>\n\nNOTE\nmore notes\n\n00:00:03.000 --> 00:00:04.000 line:90%\nTwo<00:00:03.500> words\n";
        let got = parse(src, CaptionFormat::Vtt).unwrap();
        assert_eq!(got, [Cue { place: Some(CaptionPlace::Top), ..cue(1000, 2000, "Tom & Jerry <3") }, cue(3000, 4000, "Two words")]);
    }

    #[test]
    fn what_is_written_reads_back() {
        let list = [
            cue(0, 1, "a"),
            cue(1234, 5678, "Two\nlines & <angles> --> 5"),
            Cue { place: Some(CaptionPlace::Top), ..cue(3_599_999, 3_600_001, "Ü 你好") },
            Cue { place: Some(CaptionPlace::Middle), ..cue(3_700_000, 3_800_000, "7") },
        ];
        for f in CaptionFormat::ALL {
            assert_eq!(parse(&write(&list, f, CaptionPlace::Bottom), f).unwrap(), list, "{f:?}");
        }
        assert_eq!(write(&list[1..2], CaptionFormat::Srt, CaptionPlace::Bottom), "1\n00:00:01,234 --> 00:00:05,678\nTwo\nlines & <angles> --> 5\n\n");
        assert_eq!(write(&[cue(0, 5, " \n"), cue(5, 6, "x")], CaptionFormat::Srt, CaptionPlace::Top), "1\n00:00:00,005 --> 00:00:00,006\n{\\an8}x\n\n", "empty ones are left out");
    }

    #[test]
    fn old_encodings_read() {
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("Ünï".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(decode(&utf16), "Ünï");
        assert_eq!(decode("\u{feff}é".as_bytes()), "é");
        assert_eq!(decode(b"caf\xe9 \x93ok\x94"), "café “ok”");
    }

    #[test]
    fn other_files_are_refused() {
        for bad in ["", "just words", "a --> b\nx", "99999999999:00:00,0 --> 1:0:0,0\nx", "00:00:02,000 --> 00:00:01,000\nbackwards", "00:00:01,é --> 00:00:02,000\nx"] {
            assert_eq!(parse(bad, CaptionFormat::Srt), Err(CaptionError::Empty), "{bad:?}");
        }
        assert_eq!(parse("<é{\\&<", CaptionFormat::Srt), Err(CaptionError::Empty));
        assert_eq!(plain("<é{\\&<é", CaptionFormat::Vtt).0, "<é{\\&<é", "unclosed markup is text");
        assert_eq!((CaptionFormat::of_file("a.SRT"), CaptionFormat::of_file("srt")), (Some(CaptionFormat::Srt), None));
    }

    #[test]
    fn languages_from_names() {
        for (name, lang) in [("film.en.srt", "en"), ("film.pt-BR.srt", "pt-BR"), ("Film.DE.vtt", "de"), ("film.srt", ""), ("my.big.srt", ""), ("v1.2.srt", "")] {
            assert_eq!(language_of(name), lang, "{name}");
        }
    }
}
