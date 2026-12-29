//! Final Cut Pro's XML, version 1.7: old enough that everything reads it.
//!
//! Its timeline is not tracks but a *storyline*: one run of clips and gaps
//! (the first video track), to which all else is attached, in lanes above and
//! below. Times are fractions of a second. A clip's `start` is in its media's
//! own time (from its timecode) or, retimed, in time as played; what is
//! attached to a clip is placed in that same time.

use std::collections::HashMap;

use roxmltree::Node;
use ve_model::{MarkerColor, RemapKey};
use ve_time::{Rate, Time, TICKS_PER_SECOND};

use crate::xml::{child, Xml};
use crate::*;

const DISSOLVE: &str = "FxPlug:4731E73A-8DAC-4113-9A30-AE85B1761265";
const CROSSFADE: &str = "FFAudioTransition";
const BASIC_TITLE: &str = ".../Titles.localized/Bumper:Opener.localized/Basic Title.localized/Basic Title.moti";

fn t(t: Time) -> String {
    let (mut a, mut b) = (t.ticks().unsigned_abs(), TICKS_PER_SECOND as u64);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let g = a.max(1) as i64;
    let (n, d) = (t.ticks() / g, TICKS_PER_SECOND / g);
    if d == 1 { format!("{n}s") } else { format!("{n}/{d}s") }
}

fn seconds(s: &str) -> Option<Time> {
    let s = s.trim().strip_suffix('s')?;
    let ticks = match s.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.parse::<i128>().ok()?, d.parse::<i128>().ok().filter(|d| *d > 0)?);
            (n.checked_mul(TICKS_PER_SECOND as i128)?) / d
        }
        None => match s.parse::<i64>() {
            Ok(n) => n as i128 * TICKS_PER_SECOND as i128,
            Err(_) => (s.parse::<f64>().ok().filter(|v| v.is_finite())? * TICKS_PER_SECOND as f64) as i128,
        },
    };
    // (A thousand hours is no edit.)
    (ticks.abs() < 3_600_000 * TICKS_PER_SECOND as i128).then_some(Time(ticks as i64))
}

struct Writer<'a> {
    cut: &'a Cut,
    notes: &'a mut Notes,
    x: Xml,
    /// Formats: frame rate and size, by id.
    formats: Vec<(Rate, [u32; 2])>,
    styles: usize,
}

pub fn write(cut: &Cut, notes: &mut Notes) -> String {
    let Some(main) = cut.sequences.first() else { return String::new() };
    let mut w = Writer { cut, notes, x: Xml::new("fcpxml"), formats: Vec::new(), styles: 0 };
    for s in &cut.sequences {
        w.format(s.rate, s.size);
    }
    for m in cut.media.iter().filter(|m| m.video) {
        w.format(m.rate.unwrap_or(main.rate), m.size.unwrap_or(main.size));
    }
    w.x.open("fcpxml", &[("version", "1.7")]);
    w.x.open("resources", &[]);
    for (i, (r, size)) in w.formats.clone().into_iter().enumerate() {
        w.x.leaf("format", &[("id", &format!("f{}", i + 1)), ("frameDuration", &t(r.frame_duration())), ("width", &size[0].to_string()), ("height", &size[1].to_string())]);
    }
    for (i, m) in cut.media.iter().enumerate() {
        let id = format!("a{}", i + 1);
        let src = to_url(m.path.as_deref().unwrap_or(&m.name));
        let (start, duration) = (t(m.start.unwrap_or(Time::ZERO)), t(m.duration.unwrap_or(Time::ZERO)));
        let format = m.video.then(|| w.format(m.rate.unwrap_or(main.rate), m.size.unwrap_or(main.size)));
        let (sources, channels) = (m.audio.len().to_string(), m.audio.first().copied().unwrap_or(2).to_string());
        let mut a = vec![("id", id.as_str()), ("name", &m.name), ("src", &src), ("start", &start), ("duration", &duration)];
        if let Some(f) = &format {
            a.extend([("hasVideo", "1"), ("format", f.as_str())]);
        }
        if !m.audio.is_empty() {
            a.extend([("hasAudio", "1"), ("audioSources", sources.as_str()), ("audioChannels", &channels)]);
        }
        w.x.leaf("asset", &a);
    }
    w.x.leaf("effect", &[("id", "dissolve"), ("name", "Cross Dissolve"), ("uid", DISSOLVE)]);
    w.x.leaf("effect", &[("id", "crossfade"), ("name", "Audio Crossfade"), ("uid", CROSSFADE)]);
    w.x.leaf("effect", &[("id", "title"), ("name", "Basic Title"), ("uid", BASIC_TITLE)]);
    for (i, s) in cut.sequences.iter().enumerate().skip(1) {
        w.x.open("media", &[("id", &format!("n{i}")), ("name", &s.name)]);
        w.sequence(s);
        w.x.close();
    }
    w.x.close();
    w.x.open("library", &[]);
    w.x.open("event", &[("name", named(&main.name, "Timeline"))]);
    w.x.open("project", &[("name", named(&main.name, "Timeline"))]);
    w.sequence(main);
    for _ in 0..4 {
        w.x.close();
    }
    w.x.out
}

/// A clip and, when its own sound goes along with it, that; and its lane.
#[derive(Clone, Copy)]
struct Item<'a> {
    c: &'a Clip,
    with: Option<&'a Clip>,
    sound: bool,
    enabled: bool,
    lane: i32,
}

impl<'a> Writer<'a> {
    fn format(&mut self, r: Rate, size: [u32; 2]) -> String {
        let i = self.formats.iter().position(|f| *f == (r, size)).unwrap_or_else(|| {
            self.formats.push((r, size));
            self.formats.len() - 1
        });
        format!("f{}", i + 1)
    }

    fn sequence(&mut self, s: &'a Seq) {
        let end = s.tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.end())).max().unwrap_or(Time::ZERO);
        let format = self.format(s.rate, s.size);
        let drop = if s.rate.is_drop_frame_rate() { "DF" } else { "NDF" };
        self.x.open("sequence", &[("format", &format), ("duration", &t(end)), ("tcStart", &t(s.start)), ("tcFormat", drop)]);
        self.x.open("spine", &[]);
        // A clip's own sound, untouched, stays in it.
        let picture: Vec<&Lane> = s.tracks.iter().filter(|t| !t.sound).collect();
        let sound: Vec<&Lane> = s.tracks.iter().filter(|t| t.sound).collect();
        let mut taken: Vec<*const Clip> = Vec::new();
        let mut items: Vec<Vec<Item>> = Vec::new();
        for (k, l) in picture.iter().enumerate() {
            let mut row = Vec::new();
            for c in &l.clips {
                let own = |a: &&Clip| {
                    let alone = match &a.what {
                        What::Media { media, .. } => self.cut.media[*media].audio.len() == 1,
                        _ => true,
                    };
                    let same = matches!((&a.what, &c.what), (What::Media { media: x, .. }, What::Media { media: y, .. }) if x == y) || (matches!(a.what, What::Nest(_)) && a.what == c.what);
                    alone && same && a.link == c.link && a.link.is_some() && (a.start, a.duration, a.begins, &a.retime, a.enabled) == (c.start, c.duration, c.begins, &c.retime, c.enabled)
                        && (a.dissolve_in.is_none() || a.dissolve_in == c.dissolve_in)
                        && (a.dissolve_out.is_none() || a.dissolve_out == c.dissolve_out)
                };
                let with = sound.iter().filter(|t| t.enabled == l.enabled).flat_map(|t| &t.clips).find(own).filter(|a| !taken.contains(&(*a as *const _)));
                taken.extend(with.map(|a| a as *const _));
                if can(c) {
                    row.push(Item { c, with, sound: false, enabled: l.enabled && c.enabled, lane: k as i32 });
                }
            }
            items.push(row);
        }
        for (k, l) in sound.iter().enumerate() {
            let row = l.clips.iter().filter(|a| !taken.contains(&(*a as *const _)) && can(a)).map(|c| Item { c, with: None, sound: true, enabled: l.enabled && c.enabled, lane: -(k as i32 + 1) }).collect();
            items.push(row);
        }
        for l in &s.tracks {
            l.clips.iter().filter(|c| !can(c)).map(|c| &c.what).for_each(|w| {
                let name = match w {
                    What::Color(_) => "A colour matte",
                    What::Other(n) => n,
                    _ => "Something",
                };
                self.notes.add(format!("{name} is left out: other editors have nothing like it."));
            });
        }
        // The storyline, with gaps in it, to the very end.
        let mut spine: Vec<(Time, Time, Option<Item>)> = Vec::new();
        let mut at = Time::ZERO;
        for i in items.first().into_iter().flatten().filter(|i| !i.sound) {
            if i.c.start > at {
                spine.push((at, i.c.start, None));
            }
            spine.push((i.c.start, i.c.end(), Some(*i)));
            at = i.c.end();
        }
        if end > at {
            spine.push((at, end, None));
        }
        let first = usize::from(items.first().is_some_and(|r| r.iter().all(|i| !i.sound)) && !picture.is_empty());
        // The rest, in runs: clips joined by a dissolve go as a storyline of
        // their own.
        let mut runs: Vec<Vec<Item>> = Vec::new();
        for row in items.iter().skip(first) {
            for i in row {
                match runs.last_mut().filter(|r| r.last().is_some_and(|l| l.lane == i.lane && l.sound == i.sound && l.c.end() == i.c.start && i.c.dissolve_in.is_some())) {
                    Some(r) => r.push(*i),
                    None => runs.push(vec![*i]),
                }
            }
        }
        for (from, to, item) in &spine {
            let here: Vec<&Vec<Item>> = runs.iter().filter(|r| r[0].c.start >= *from && r[0].c.start < *to).collect();
            let marks: Vec<&Mark> = s.marks.iter().filter(|m| m.time >= *from && m.time < *to).collect();
            match item {
                Some(i) => {
                    self.dissolve(i.c.start, i, true);
                    self.item(i, &t(*from), false, &here, &marks);
                    self.dissolve(i.c.end(), i, false);
                }
                None => {
                    self.x.open("gap", &[("name", "Gap"), ("offset", &t(*from)), ("start", "0s"), ("duration", &t(*to - *from))]);
                    self.attached(&here, &marks, *from, Time::ZERO);
                    self.x.close();
                }
            }
        }
        self.x.close();
        self.x.close();
    }

    /// The dissolve at `i`'s head, or its tail, at `at`: of its picture, its
    /// sound, or both.
    fn dissolve(&mut self, at: Time, i: &Item, head: bool) {
        let of = |c: &Clip| if head { c.dissolve_in } else { c.dissolve_out };
        let Some((before, after)) = of(i.c).filter(|d| d.0 + d.1 > Time::ZERO) else { return };
        self.x.open("transition", &[("name", "Cross Dissolve"), ("offset", &t(at - before)), ("duration", &t(before + after))]);
        if !i.sound {
            self.x.leaf("filter-video", &[("ref", "dissolve"), ("name", "Cross Dissolve")]);
        }
        if i.sound || i.with.is_some_and(|a| of(a).is_some()) {
            self.x.leaf("filter-audio", &[("ref", "crossfade"), ("name", "Audio Crossfade")]);
        }
        self.x.close();
    }

    /// What hangs on a clip that is at `at`, whose own time there is `local`.
    fn attached(&mut self, runs: &[&Vec<Item<'a>>], marks: &[&Mark], at: Time, local: Time) {
        for run in runs {
            let offset = t(local + run[0].c.start - at);
            let joined = run.len() > 1 || run[0].c.dissolve_in.is_some() || run.iter().any(|i| i.c.dissolve_out.is_some());
            if joined {
                self.x.open("spine", &[("lane", &run[0].lane.to_string()), ("offset", &offset)]);
                for i in *run {
                    self.dissolve(i.c.start - run[0].c.start, i, true);
                    self.item(i, &t(i.c.start - run[0].c.start), false, &[], &[]);
                    self.dissolve(i.c.end() - run[0].c.start, i, false);
                }
                self.x.close();
            } else {
                self.item(&run[0], &offset, true, &[], &[]);
            }
        }
        for m in marks {
            let (start, d) = (t(local + m.time - at), t(m.duration.max(Time::from_seconds_f64(0.01))));
            self.x.leaf("marker", &[("start", &start), ("duration", &d), ("value", named(&m.name, "Marker")), ("note", &m.comment)]);
        }
    }

    fn item(&mut self, i: &Item<'a>, offset: &str, lane: bool, runs: &[&Vec<Item<'a>>], marks: &[&Mark]) {
        let c = i.c;
        // Retimed, its own time is as played: the media whole, at speed.
        let first = match &c.what {
            What::Media { media, .. } => self.cut.media[*media].start.unwrap_or(Time::ZERO),
            _ => Time::ZERO,
        };
        let whole = match &c.what {
            What::Media { media, .. } => self.cut.media[*media].duration,
            What::Nest(n) => self.cut.sequences[*n].tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.end())).max(),
            _ => None,
        }
        .unwrap_or(c.begins + c.duration);
        let (start, map): (Time, Vec<(Time, Time)>) = match &c.retime {
            r if r.is_normal() => (first + c.begins, Vec::new()),
            Retime::Speed(r) => {
                let back = r.num < 0;
                let inverse = Ratio::new(r.den, r.num.abs());
                let long = inverse.apply(whole);
                let start = inverse.apply(if back { whole - c.begins } else { c.begins });
                (first + start, vec![(first, if back { first + whole } else { first }), (first + long, if back { first } else { first + whole })])
            }
            Retime::Remap(keys) => {
                let mut m: Vec<(Time, Time)> = keys.iter().map(|k| (first + k.time, first + c.begins + k.offset)).collect();
                // From its start to its end, whatever the keys span.
                for at in [Time::ZERO, c.duration] {
                    if !keys.iter().any(|k| k.time == at) {
                        m.push((first + at, first + c.begins + c.retime.offset(at)));
                    }
                }
                m.sort();
                (first, m)
            }
        };
        let (lane_s, start_s, duration) = (i.lane.to_string(), t(start), t(c.duration));
        let mut a: Vec<(&str, &str)> = Vec::new();
        let of = match &c.what {
            What::Media { media, .. } => format!("a{}", media + 1),
            What::Nest(n) => format!("n{n}"),
            _ => "title".into(),
        };
        a.push(("ref", &of));
        if lane {
            a.push(("lane", &lane_s));
        }
        a.extend([("offset", offset), ("name", c.name.as_str()), ("start", &start_s), ("duration", &duration)]);
        if !i.enabled {
            a.push(("enabled", "0"));
        }
        let title = matches!(c.what, What::Title { .. });
        let has_sound = match &c.what {
            What::Media { media, .. } => !self.cut.media[*media].audio.is_empty(),
            What::Nest(_) => true,
            _ => false,
        };
        if i.sound {
            a.push(("srcEnable", "audio"));
        } else if has_sound && i.with.is_none() {
            a.push(("srcEnable", "video"));
        }
        self.x.open(match &c.what { What::Nest(_) => "ref-clip", What::Title { .. } => "title", _ => "asset-clip" }, &a);
        if let What::Title { text, font, size, color } = &c.what {
            self.styles += 1;
            let id = format!("ts{}", self.styles);
            self.x.inline("text", "text-style", &[("ref", &id)], text);
            self.x.open("text-style-def", &[("id", &id)]);
            let rgba = color.map(|v| format!("{v:.4}")).join(" ");
            self.x.leaf("text-style", &[("font", named(font, "Helvetica")), ("fontSize", &format!("{size:.1}")), ("fontColor", &rgba), ("alignment", "center")]);
            self.x.close();
        }
        if !map.is_empty() {
            self.x.open("timeMap", &[]);
            for (time, value) in map {
                self.x.leaf("timept", &[("time", &t(time)), ("value", &t(value)), ("interp", "linear")]);
            }
            self.x.close();
        }
        if !i.sound {
            self.look(c, title);
        }
        let volume = if i.sound { Some(c) } else { i.with }.map_or(0.0, |a| a.look.volume_db);
        if volume != 0.0 {
            self.x.leaf("adjust-volume", &[("amount", &format!("{volume:.2}dB"))]);
        }
        self.attached(runs, marks, c.start, start);
        self.x.close();
    }

    fn look(&mut self, c: &Clip, title: bool) {
        let l = &c.look;
        let s = self.cut.sequences.iter().find(|s| s.tracks.iter().any(|t| t.clips.iter().any(|x| std::ptr::eq(x, c)))).unwrap_or(&self.cut.sequences[0]);
        // Against the size that fits the frame.
        let scale = if title { 1.0 } else { l.scale.map_or(1.0, |v| v / 100.0 / fit(self.cut, c, s)) };
        if l.offset != [0.0; 2] || (scale - 1.0).abs() > 1e-3 || l.rotation != 0.0 {
            // In hundredths of the frame's height, up; turned the other way.
            let k = 100.0 / s.size[1].max(1) as f64;
            let (position, scale, rotation) = (format!("{:.4} {:.4}", l.offset[0] * k, -l.offset[1] * k + 0.0), format!("{scale:.5} {scale:.5}"), format!("{:.4}", -l.rotation + 0.0));
            self.x.leaf("adjust-transform", &[("position", &position), ("scale", &scale), ("rotation", &rotation)]);
        }
        if l.opacity != 100.0 {
            self.x.leaf("adjust-blend", &[("amount", &format!("{:.4}", l.opacity / 100.0))]);
        }
    }
}

fn can(c: &Clip) -> bool {
    !matches!(c.what, What::Color(_) | What::Other(_))
}

/// How much of its own size `c`'s picture is shown at to fit `s`'s frame.
fn fit(cut: &Cut, c: &Clip, s: &Seq) -> f64 {
    let size = match &c.what {
        What::Media { media, .. } => cut.media[*media].size,
        What::Nest(n) => Some(cut.sequences[*n].size),
        _ => None,
    };
    size.filter(|z| z[0] > 0 && z[1] > 0).map_or(1.0, |z| (s.size[0] as f64 / z[0] as f64).min(s.size[1] as f64 / z[1] as f64))
}

// ---- reading ----------------------------------------------------------------

struct Reader<'a, 'n> {
    cut: Cut,
    notes: &'n mut Notes,
    formats: HashMap<&'a str, (Option<Rate>, Option<[u32; 2]>)>,
    assets: HashMap<&'a str, usize>,
    nests: HashMap<&'a str, Node<'a, 'a>>,
    made: HashMap<&'a str, usize>,
    links: usize,
}

/// Clips as they are met: pictures by lane, and sound by lane.
#[derive(Default)]
struct Found {
    picture: Vec<(i32, Clip)>,
    sound: Vec<(i32, Clip)>,
    marks: Vec<Mark>,
}

pub fn read(s: &str, notes: &mut Notes) -> Result<Cut, String> {
    let doc = xml::parse(s)?;
    let mut r = Reader { cut: Cut::default(), notes, formats: HashMap::new(), assets: HashMap::new(), nests: HashMap::new(), made: HashMap::new(), links: 0 };
    let num = |n: Node, k: &str| n.attribute(k).and_then(|v| v.parse::<u32>().ok()).filter(|v| *v > 0);
    for f in doc.descendants().filter(|n| n.has_tag_name("format")) {
        let rate = f.attribute("frameDuration").and_then(seconds).filter(|d| *d > Time::ZERO).and_then(|d| rate_of(1.0 / d.as_seconds_f64()));
        r.formats.insert(f.attribute("id").unwrap_or(""), (rate, num(f, "width").zip(num(f, "height")).map(|(w, h)| [w, h])));
    }
    for a in doc.descendants().filter(|n| n.has_tag_name("asset")) {
        // (Its file is a child of it from 1.9 on.)
        let src = a.attribute("src").or_else(|| a.children().find(|m| m.has_tag_name("media-rep") && m.attribute("kind") != Some("proxy-media")).and_then(|m| m.attribute("src")));
        let path = src.map(from_url);
        let (rate, size) = a.attribute("format").and_then(|f| r.formats.get(f)).copied().unwrap_or_default();
        let has = |k: &str| a.attribute(k) == Some("1");
        let sources = num(a, "audioSources").unwrap_or(1).min(64);
        let name = path.as_deref().map(file_name).filter(|n| !n.is_empty()).or(a.attribute("name")).unwrap_or("").to_string();
        r.assets.insert(a.attribute("id").unwrap_or(""), r.cut.media.len());
        r.cut.media.push(Media {
            name,
            path,
            duration: a.attribute("duration").and_then(seconds).filter(|d| *d > Time::ZERO),
            start: Some(a.attribute("start").and_then(seconds).unwrap_or(Time::ZERO)),
            rate,
            size: size.filter(|_| has("hasVideo")),
            video: has("hasVideo"),
            audio: if has("hasAudio") { vec![num(a, "audioChannels").unwrap_or(2).min(64) as u16; sources as usize] } else { vec![] },
        });
    }
    for m in doc.descendants().filter(|n| n.has_tag_name("media")) {
        if let (Some(id), Some(s)) = (m.attribute("id"), child(m, "sequence")) {
            r.nests.insert(id, s);
        }
    }
    let projects: Vec<Node> = doc.descendants().filter(|n| n.has_tag_name("project")).collect();
    if projects.len() > 1 {
        r.notes.add(format!("There are {} projects in it: the first came in.", projects.len()));
    }
    let p = projects.first().ok_or("There is no project in it.")?;
    let s = child(*p, "sequence").ok_or("There is no sequence in it.")?;
    r.sequence(s, p.attribute("name").unwrap_or("Timeline"), 0);
    Ok(r.cut)
}

const CLIPS: [&str; 7] = ["asset-clip", "ref-clip", "title", "clip", "video", "audio", "spine"];

impl<'a> Reader<'a, '_> {
    fn sequence(&mut self, n: Node<'a, 'a>, name: &str, deep: usize) -> usize {
        let i = self.cut.sequences.len();
        let (rate, size) = n.attribute("format").and_then(|f| self.formats.get(f)).copied().unwrap_or_default();
        let at = |k: &str| n.attribute(k).and_then(seconds).unwrap_or(Time::ZERO);
        self.cut.sequences.push(Seq { name: name.into(), rate: rate.unwrap_or(Rate::FPS_24), size: size.unwrap_or([1920, 1080]), start: at("tcStart"), ..Seq::default() });
        let mut found = Found::default();
        if let Some(s) = child(n, "spine") {
            // (What is in it is placed from the sequence's timecode, or from 0.)
            let first = s.children().filter(|c| c.is_element()).find_map(|c| c.attribute("offset")).and_then(seconds).unwrap_or(Time::ZERO);
            let origin = if at("tcStart") > Time::ZERO && first >= at("tcStart") { at("tcStart") } else { Time::ZERO };
            self.spine(s, Time::ZERO - origin, 0, i, &mut found, deep);
        }
        let s = &mut self.cut.sequences[i];
        s.marks = found.marks;
        s.tracks = lanes(found.picture, false).into_iter().chain(lanes(found.sound, true)).collect();
        i
    }

    /// Clips after one another; `at`: where time 0 of their offsets is.
    fn spine(&mut self, s: Node<'a, 'a>, at: Time, lane: i32, seq: usize, found: &mut Found, deep: usize) {
        let mut next = Time::ZERO - at;
        // From when to when; of the picture, and of the sound.
        let mut dissolve: Option<(Time, Time, bool, bool)> = None;
        // The clip before, where it is in `found`, for a fade at its end.
        let mut last: Option<(usize, usize, Time)> = None;
        let around = |cut: Time, d: (Time, Time, bool, bool)| ((cut - d.0).max(Time::ZERO), (d.1 - cut).max(Time::ZERO));
        let fade_out = |found: &mut Found, last: Option<(usize, usize, Time)>, d: (Time, Time, bool, bool)| {
            let Some((p, a, end)) = last else { return };
            let of = found.picture.get_mut(p).filter(|_| d.2).into_iter().chain(found.sound.get_mut(a).filter(|_| d.3));
            of.filter(|x| x.1.end() == at + end).for_each(|x| x.1.dissolve_out = Some(around(end, d)));
        };
        for c in s.children().filter(|c| c.is_element()) {
            let time = |k: &str| c.attribute(k).and_then(seconds);
            let offset = time("offset").unwrap_or(next);
            if c.has_tag_name("transition") {
                if c.attribute("name").is_some_and(|n| !n.to_lowercase().contains("dissolve") && !n.is_empty()) {
                    self.notes.add("Transitions other than dissolves came in as dissolves.");
                }
                let (picture, sound) = (child(c, "filter-video").is_some(), child(c, "filter-audio").is_some());
                dissolve = Some((offset, offset + time("duration").unwrap_or(Time::ZERO), picture || !sound, sound));
                continue;
            }
            let (p, a) = (found.picture.len(), found.sound.len());
            let gap = c.has_tag_name("gap");
            let long = self.element(c, at + offset, lane, seq, found, deep);
            next = offset + long;
            if let Some(d) = dissolve.take() {
                if gap {
                    fade_out(found, last, d);
                } else {
                    // (Its own clips are pushed first, then what hangs on them.)
                    let of = found.picture.get_mut(p).filter(|_| d.2).into_iter().chain(found.sound.get_mut(a).filter(|_| d.3));
                    of.filter(|x| x.1.start == at + offset).for_each(|x| x.1.dissolve_in = Some(around(offset, d)));
                }
            }
            last = (!gap).then_some((p, a, next));
        }
        if let Some(d) = dissolve {
            fade_out(found, last, d);
        }
    }

    /// One element at `start` of the sequence, and what hangs on it. Returns
    /// how long it is.
    fn element(&mut self, n: Node<'a, 'a>, start: Time, lane: i32, seq: usize, found: &mut Found, deep: usize) -> Time {
        let time = |k: &str| n.attribute(k).and_then(seconds);
        let tag = n.tag_name().name();
        let mut local = time("start").unwrap_or(Time::ZERO);
        let mut duration = time("duration").unwrap_or(Time::ZERO);
        let mut made: Option<(Clip, bool, bool)> = None;
        match tag {
            "gap" => {}
            "asset-clip" | "video" | "audio" | "clip" => {
                // A plain clip wraps the picture or sound it is of.
                let inner = if tag == "clip" { n.children().find(|c| (c.has_tag_name("video") || c.has_tag_name("audio")) && c.attribute("lane").is_none_or(|l| l == "0")) } else { Some(n) };
                match inner.and_then(|i| i.attribute("ref")).and_then(|r| self.assets.get(r)).copied() {
                    Some(m) => {
                        let first = self.cut.media[m].start.unwrap_or(Time::ZERO);
                        let whole = self.cut.media[m].duration;
                        if time("start").is_none() {
                            local = first;
                        }
                        if time("duration").is_none() {
                            duration = whole.unwrap_or(Time::ZERO);
                        }
                        // From the wrapper's time to the media's.
                        let shift = inner.filter(|_| tag == "clip").map_or(Time::ZERO, |i| {
                            let of = |k: &str| i.attribute(k).and_then(seconds);
                            of("start").unwrap_or(first) - of("offset").unwrap_or(Time::ZERO)
                        });
                        let (begins, retime) = self.timing(n, local, duration);
                        let mut c = Clip::new(What::Media { media: m, stream: 0 }, start, duration, begins + shift - first);
                        c.retime = retime;
                        let enable = n.attribute("srcEnable").unwrap_or("all");
                        let media = &self.cut.media[m];
                        let picture = media.video && enable != "audio" && tag != "audio";
                        let sound = !media.audio.is_empty() && enable != "video" && tag != "video";
                        made = Some((c, picture, sound));
                    }
                    None => self.notes.add("Clips without a file (generators and the like) are left out."),
                }
            }
            "ref-clip" => match n.attribute("ref").and_then(|r| Some((r, *self.nests.get(r)?))) {
                Some((id, s)) if deep < 16 => {
                    let i = match self.made.get(id) {
                        Some(i) => *i,
                        None => {
                            let name = s.parent().and_then(|p| p.attribute("name")).unwrap_or("Compound Clip");
                            let i = self.sequence(s, name, deep + 1);
                            self.made.insert(id, i);
                            i
                        }
                    };
                    let (begins, retime) = self.timing(n, local, duration);
                    let mut c = Clip::new(What::Nest(i), start, duration, begins);
                    c.retime = retime;
                    let enable = n.attribute("srcEnable").unwrap_or("all");
                    let has = |sound: bool| self.cut.sequences[i].tracks.iter().any(|t| t.sound == sound);
                    made = Some((c, enable != "audio" && has(false), enable != "video" && has(true)));
                }
                _ => self.notes.add("Multicam and other compound clips this app cannot follow are left out."),
            },
            "title" => {
                let text = n.children().filter(|c| c.has_tag_name("text")).map(|t| t.descendants().filter(|d| d.is_text()).filter_map(|d| d.text()).collect::<String>()).map(|s| s.trim().to_string()).collect::<Vec<_>>().join("\n");
                let style = child(n, "text-style-def").and_then(|d| child(d, "text-style"));
                let get = |k: &str| style.and_then(|s| s.attribute(k));
                let color: Vec<f32> = get("fontColor").unwrap_or("").split_whitespace().filter_map(|v| v.parse().ok()).collect();
                let what = What::Title { text, font: get("font").unwrap_or("").into(), size: get("fontSize").and_then(|v| v.parse().ok()).unwrap_or(96.0), color: color.try_into().unwrap_or([1.0; 4]) };
                made = Some((Clip::new(what, start, duration, Time::ZERO), true, false));
            }
            "spine" => {
                self.spine(n, start, lane, seq, found, deep);
                return Time::ZERO;
            }
            _ => self.notes.add("Multicam and other compound clips this app cannot follow are left out."),
        }
        if let Some((mut c, picture, sound)) = made {
            c.name = n.attribute("name").unwrap_or("").into();
            c.enabled = n.attribute("enabled") != Some("0");
            let volume = child(n, "adjust-volume").and_then(|v| v.attribute("amount")).and_then(|a| a.trim_end_matches("dB").trim().parse::<f64>().ok()).filter(|v| v.is_finite()).unwrap_or(0.0);
            if picture && sound {
                self.links += 1;
                c.link = Some(self.links);
            }
            if n.children().any(|f| f.has_tag_name("filter-video") || f.has_tag_name("filter-audio")) {
                self.notes.add("Effects of other editors are left out.");
            }
            if picture {
                let look = self.look(n, &c, seq);
                found.picture.push((lane.max(0), Clip { look, ..c.clone() }));
            }
            if sound {
                // Every stream of it, on tracks of their own.
                let streams = match &c.what {
                    What::Media { media, .. } => self.cut.media[*media].audio.len(),
                    _ => 1,
                };
                for k in 0..streams {
                    let mut a = Clip { look: Look { volume_db: volume.max(-96.0), ..Look::default() }, ..c.clone() };
                    if let What::Media { stream, .. } = &mut a.what {
                        *stream = k;
                    }
                    if streams > 1 && a.link.is_none() {
                        self.links += 1;
                        a.link = Some(self.links);
                    }
                    let below = if lane < 0 { -lane * 100 } else { lane };
                    found.sound.push((below + k as i32, a));
                }
            }
        }
        for c in n.children().filter(|c| c.is_element()) {
            let at = |k: &str| c.attribute(k).and_then(seconds);
            if c.has_tag_name("marker") || c.has_tag_name("chapter-marker") {
                if let Some(when) = at("start").map(|m| start + m - local).filter(|w| *w >= start && *w < start + duration) {
                    let s = |k: &str| c.attribute(k).unwrap_or("").to_string();
                    let long = at("duration").filter(|d| *d > Time::from_seconds_f64(0.05)).unwrap_or(Time::ZERO);
                    found.marks.push(Mark { time: when, duration: long, name: s("value"), comment: s("note"), color: MarkerColor::Green });
                }
                continue;
            }
            let lane = c.attribute("lane").and_then(|l| l.parse::<i32>().ok()).unwrap_or(0);
            let known = CLIPS.contains(&c.tag_name().name()) || ["sync-clip", "mc-clip", "audition"].contains(&c.tag_name().name());
            if lane != 0 && known {
                self.element(c, start + at("offset").unwrap_or(local) - local, lane, seq, found, deep);
            }
        }
        duration
    }

    /// Which moment of its media a clip begins at, and how it runs from
    /// there: `local` and `duration` are its own time.
    fn timing(&mut self, n: Node, local: Time, duration: Time) -> (Time, Retime) {
        let Some(map) = child(n, "timeMap") else { return (local, Retime::default()) };
        let pts: Vec<(Time, Time)> = map.children().filter(|p| p.has_tag_name("timept")).filter_map(|p| Some((seconds(p.attribute("time")?)?, seconds(p.attribute("value")?)?))).collect();
        if pts.len() < 2 || pts.windows(2).any(|w| w[1].0 <= w[0].0) {
            return (local, Retime::default());
        }
        let value = |t: Time| {
            let i = pts.partition_point(|p| p.0 <= t).clamp(1, pts.len() - 1);
            let (a, b) = (pts[i - 1], pts[i]);
            let k = (b.1 - a.1).ticks() as i128 * (t - a.0).ticks() as i128;
            let d = (b.0 - a.0).ticks() as i128;
            a.1 + Time(((2 * k + d * k.signum()) / (2 * d)) as i64)
        };
        let begins = value(local);
        let inside: Vec<Time> = pts.iter().map(|p| p.0).filter(|t| *t > local && *t < local + duration).collect();
        if inside.is_empty() {
            let i = pts.partition_point(|p| p.0 <= local).clamp(1, pts.len() - 1);
            let (a, b) = (pts[i - 1], pts[i]);
            return (begins, at_speed((b.1 - a.1).ticks() as f64 / (b.0 - a.0).ticks() as f64));
        }
        if map.children().any(|p| p.has_tag_name("timept") && p.attribute("interp") != Some("linear")) {
            self.notes.add("Eased speed ramps came in with straight ones.");
        }
        let keys = std::iter::once(local).chain(inside).chain([local + duration]).map(|t| RemapKey { time: t - local, offset: value(t) - begins }).collect();
        (begins, Retime::Remap(keys))
    }

    fn look(&mut self, n: Node, c: &Clip, seq: usize) -> Look {
        let mut l = Look::default();
        let pair = |s: Option<&str>| s.and_then(|s| { let v: Vec<f64> = s.split_whitespace().filter_map(|v| v.parse().ok()).filter(|v: &f64| v.is_finite()).collect(); <[f64; 2]>::try_from(v).ok() });
        let s = &self.cut.sequences[seq];
        if let Some(x) = child(n, "adjust-transform").filter(|x| x.attribute("enabled") != Some("0")) {
            let k = s.size[1] as f64 / 100.0;
            let p = pair(x.attribute("position")).unwrap_or([0.0; 2]);
            l.offset = [p[0] * k, 0.0 - p[1] * k];
            l.rotation = 0.0 - x.attribute("rotation").and_then(|r| r.parse::<f64>().ok()).filter(|r| r.is_finite()).unwrap_or(0.0);
            let scale = pair(x.attribute("scale")).unwrap_or([1.0; 2]);
            if (scale[0] - scale[1]).abs() > 1e-3 {
                self.notes.add("Clips stretched more one way than the other came in evenly sized.");
            }
            if scale[0] != 1.0 && !matches!(c.what, What::Title { .. }) {
                l.scale = Some(scale[0].abs() * 100.0 * fit(&self.cut, c, &self.cut.sequences[seq]));
            }
            if x.children().any(|p| p.has_tag_name("param")) {
                self.notes.add("Animated size, position and rotation came in as they are at the start.");
            }
        }
        if let Some(a) = child(n, "adjust-blend").and_then(|b| b.attribute("amount")).and_then(|a| a.parse::<f64>().ok()) {
            l.opacity = (a * 100.0).clamp(0.0, 100.0);
        }
        if child(n, "adjust-crop").is_some() {
            self.notes.add("Crops did not come in.");
        }
        l
    }
}

/// Tracks for clips by lane: each on the first from its lane's up that has
/// room for it.
fn lanes(mut clips: Vec<(i32, Clip)>, sound: bool) -> Vec<Lane> {
    let mut numbers: Vec<i32> = clips.iter().map(|c| c.0).collect();
    numbers.sort_unstable();
    numbers.dedup();
    clips.sort_by_key(|c| (c.0, c.1.start));
    let mut out: Vec<Vec<Clip>> = Vec::new();
    for (lane, c) in clips {
        let from = numbers.partition_point(|n| *n < lane);
        let free = |t: &Vec<Clip>| t.iter().all(|x| x.end() <= c.start || x.start >= c.end());
        // (Sound has no order to keep: the first with room.)
        let k = (if sound { 0 } else { from }..).find(|k| out.get(*k).is_none_or(free)).unwrap_or(0);
        while out.len() <= k {
            out.push(Vec::new());
        }
        out[k].push(c);
    }
    let letter = if sound { "A" } else { "V" };
    out.into_iter().enumerate().map(|(i, clips)| Lane { sound, name: format!("{letter}{}", i + 1), enabled: true, clips }).collect()
}
