//! Final Cut Pro 7's XML (`xmeml`), which Premiere and Resolve still read and
//! write. Frame counts throughout.
//!
//! - A clip's `in` and `out` count from its media's first frame (not its
//!   timecode), after any change of speed.
//! - Beside a dissolve a clip's `start` or `end` is -1: it lasts to the
//!   dissolve's far end, and its `in` and `out` with it.
//! - Sound is one channel a track; Premiere marks the two of a stereo track
//!   with attributes of its own.

use std::collections::HashMap;

use roxmltree::Node;
use ve_model::MarkerColor;
use ve_time::{Rate, Time, Timecode};

use crate::xml::{child, number, text, Xml};
use crate::*;

fn flag(b: bool) -> &'static str {
    if b { "TRUE" } else { "FALSE" }
}

fn is_true(s: Option<&str>, or: bool) -> bool {
    s.map_or(or, |s| s.eq_ignore_ascii_case("true") || s == "1")
}

struct Writer<'a> {
    cut: &'a Cut,
    notes: &'a mut Notes,
    x: Xml,
    /// Media and sequences written in full already: after that, by id.
    media: Vec<bool>,
    sequences: Vec<bool>,
    ids: usize,
}

pub fn write(cut: &Cut, notes: &mut Notes) -> String {
    let mut w = Writer { cut, notes, x: Xml::new("xmeml"), media: vec![false; cut.media.len()], sequences: vec![false; cut.sequences.len()], ids: 0 };
    w.x.open("xmeml", &[("version", "5")]);
    if !cut.sequences.is_empty() {
        w.sequence(0);
    }
    w.x.close();
    w.x.out
}

impl Writer<'_> {
    fn rate(&mut self, r: Rate) {
        self.x.open("rate", &[]);
        self.x.text("timebase", &[], r.nominal_fps());
        self.x.text("ntsc", &[], flag(r.as_f64().fract() != 0.0));
        self.x.close();
    }

    fn timecode(&mut self, t: Time, r: Rate) {
        self.x.open("timecode", &[]);
        self.rate(r);
        self.x.text("string", &[], Timecode::from_time(t, r, r.is_drop_frame_rate()));
        self.x.text("frame", &[], frames(t, r));
        self.x.text("displayformat", &[], if r.is_drop_frame_rate() { "DF" } else { "NDF" });
        self.x.close();
    }

    fn picture(&mut self, size: [u32; 2], r: Option<Rate>) {
        self.x.open("samplecharacteristics", &[]);
        if let Some(r) = r {
            self.rate(r);
        }
        self.x.text("width", &[], size[0]);
        self.x.text("height", &[], size[1]);
        self.x.text("pixelaspectratio", &[], "square");
        self.x.close();
    }

    fn sequence(&mut self, i: usize) {
        let s = &self.cut.sequences[i];
        let id = format!("sequence-{}", i + 1);
        if std::mem::replace(&mut self.sequences[i], true) {
            return self.x.leaf("sequence", &[("id", &id)]);
        }
        self.x.open("sequence", &[("id", &id)]);
        let end = s.tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.end())).max().unwrap_or(Time::ZERO);
        self.x.text("name", &[], &s.name);
        self.x.text("duration", &[], frames(end, s.rate));
        self.rate(s.rate);
        self.timecode(s.start, s.rate);
        // Each clip's elements: an id for every one of its channels, and
        // where they are, for the links between them.
        let mut lanes: Vec<(&Lane, usize, usize)> = Vec::new();
        for t in &s.tracks {
            let n = if t.sound { t.clips.iter().map(|c| self.channels(c)).max().unwrap_or(1) } else { 1 };
            lanes.extend((0..n).map(|k| (t, k, n)));
        }
        let mut together: HashMap<usize, Vec<(String, bool, usize, usize)>> = HashMap::new();
        let mut ids: Vec<Vec<Option<String>>> = Vec::new();
        for (li, (t, k, _)) in lanes.iter().enumerate() {
            let place = lanes[..li].iter().filter(|l| l.0.sound == t.sound).count() + 1;
            let mut row = Vec::new();
            for (ci, c) in t.clips.iter().enumerate() {
                let there = self.can(c) && *k < if t.sound { self.channels(c) } else { 1 };
                row.push(there.then(|| {
                    self.ids += 1;
                    let id = format!("clipitem-{}", self.ids);
                    // The channels of one clip belong together even when it
                    // is linked to nothing else.
                    let group = c.link.unwrap_or(usize::MAX / 2 + lanes[..li].iter().position(|l| std::ptr::eq(l.0, *t)).unwrap_or(li) * 100_000 + ci);
                    together.entry(group).or_default().push((id.clone(), t.sound, place, ci + 1));
                    id
                }));
            }
            ids.push(row);
        }
        self.x.open("media", &[]);
        for sound in [false, true] {
            self.x.open(if sound { "audio" } else { "video" }, &[]);
            if sound {
                self.x.text("numOutputChannels", &[], 2);
            }
            self.x.open("format", &[]);
            if sound {
                self.x.open("samplecharacteristics", &[]);
                self.x.text("depth", &[], 16);
                self.x.text("samplerate", &[], 48000);
                self.x.close();
            } else {
                self.picture(s.size, Some(s.rate));
            }
            self.x.close();
            for (li, (t, k, n)) in lanes.iter().enumerate().filter(|(_, l)| l.0.sound == sound) {
                let (index, count) = (k.to_string(), n.to_string());
                let attrs = [("currentExplodedTrackIndex", index.as_str()), ("totalExplodedTrackCount", &count), ("premiereTrackType", if *n == 2 { "Stereo" } else { "Mono" })];
                self.x.open("track", if sound { &attrs } else { &[] });
                for (ci, c) in t.clips.iter().enumerate() {
                    if let Some(id) = ids[li][ci].clone() {
                        let group = together.values().find(|g| g.iter().any(|x| x.0 == id)).cloned().unwrap_or_default();
                        self.clip(s, t, ci, *k, &id, &group);
                    } else if *k == 0 {
                        self.skipped(c);
                    }
                }
                self.x.text("enabled", &[], flag(t.enabled));
                self.x.text("locked", &[], "FALSE");
                self.x.close();
            }
            self.x.close();
        }
        self.x.close();
        for m in &s.marks {
            self.x.open("marker", &[]);
            self.x.text("name", &[], &m.name);
            self.x.text("comment", &[], &m.comment);
            self.x.text("in", &[], frames(m.time, s.rate));
            self.x.text("out", &[], if m.duration > Time::ZERO { frames(m.time + m.duration, s.rate) } else { -1 });
            self.x.close();
        }
        self.x.close();
    }

    fn can(&self, c: &Clip) -> bool {
        matches!(c.what, What::Media { .. } | What::Nest(_))
    }

    fn skipped(&mut self, c: &Clip) {
        match &c.what {
            What::Title { .. } | What::Color(_) => self.notes.add("Titles and colour mattes are left out: this format has no common way to say them."),
            What::Other(n) => self.notes.add(format!("{n} is left out: other editors have nothing like it.")),
            _ => {}
        }
    }

    fn channels(&self, c: &Clip) -> usize {
        match &c.what {
            What::Media { media, stream } => self.cut.media[*media].audio.get(*stream).map_or(1, |n| (*n).clamp(1, 2) as usize),
            _ => 2,
        }
    }

    fn clip(&mut self, s: &Seq, t: &Lane, ci: usize, channel: usize, id: &str, group: &[(String, bool, usize, usize)]) {
        let c = &t.clips[ci];
        let r = s.rate;
        let next = t.clips.get(ci + 1).filter(|n| n.start == c.end()).and_then(|n| n.dissolve_in);
        let head = c.dissolve_in.filter(|d| d.0 + d.1 > Time::ZERO);
        let tail = next.or(c.dissolve_out).filter(|d| d.0 + d.1 > Time::ZERO);
        if let Some((before, after)) = head {
            let from_black = ci.checked_sub(1).is_none_or(|p| t.clips[p].end() != c.start || !self.can(&t.clips[p]));
            self.dissolve(r, t.sound, c.start - before, c.start + after, if from_black { "start-black" } else { "center" });
        }
        let speed = c.speed();
        if c.remapped() {
            self.notes.add("Speed ramps are written as one speed, their average.");
        }
        // In and out count in frames as played, from the start of the media
        // (from its end, when it plays backwards).
        let whole = match &c.what {
            What::Media { media, .. } => self.cut.media[*media].duration,
            What::Nest(i) => self.cut.sequences[*i].tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.end())).max(),
            _ => None,
        };
        let played = |t: Time| if speed == 0.0 { t } else { Time::from_seconds_f64(t.as_seconds_f64() / speed.abs()) };
        let from = if speed < 0.0 { played(whole.unwrap_or(c.begins) - c.begins) } else if speed == 1.0 || speed == 0.0 { c.begins } else { played(c.begins) };
        let (before, after) = (head.map_or(Time::ZERO, |d| d.0), tail.map_or(Time::ZERO, |d| d.1));
        let first = frames(from, r) - frames(before, r);
        let length = frames(c.end(), r) - frames(c.start, r) + frames(before, r) + frames(after, r);
        let stereo = t.sound && self.channels(c) == 2;
        let attrs = [("id", id), ("premiereChannelType", "stereo")];
        self.x.open("clipitem", &attrs[..if stereo { 2 } else { 1 }]);
        self.x.text("name", &[], &c.name);
        self.x.text("enabled", &[], flag(c.enabled));
        self.x.text("duration", &[], frames(whole.map_or(c.duration, played), r).max(first + length));
        self.rate(r);
        self.x.text("start", &[], if head.is_some() { -1 } else { frames(c.start, r) });
        self.x.text("end", &[], if tail.is_some() { -1 } else { frames(c.end(), r) });
        self.x.text("in", &[], first);
        self.x.text("out", &[], first + length);
        match &c.what {
            What::Media { media, stream } => {
                self.file(*media);
                if t.sound {
                    let base: usize = self.cut.media[*media].audio.iter().take(*stream).map(|n| *n as usize).sum();
                    self.x.open("sourcetrack", &[]);
                    self.x.text("mediatype", &[], "audio");
                    self.x.text("trackindex", &[], base + channel + 1);
                    self.x.close();
                }
            }
            What::Nest(i) => {
                self.sequence(*i);
                if t.sound {
                    self.x.open("sourcetrack", &[]);
                    self.x.text("mediatype", &[], "audio");
                    self.x.text("trackindex", &[], channel + 1);
                    self.x.close();
                }
            }
            _ => {}
        }
        if speed != 1.0 {
            self.filter("Time Remap", "timeremap", "motion", t.sound, &[("variablespeed", "0".into()), ("speed", format!("{:.4}", speed.abs() * 100.0)), ("reverse", flag(speed < 0.0).into()), ("frameblending", "FALSE".into())]);
        }
        let l = &c.look;
        if t.sound {
            if l.volume_db != 0.0 {
                self.filter("Audio Levels", "audiolevels", "audiolevels", true, &[("level", format!("{:.6}", 10f64.powf(l.volume_db / 20.0)))]);
            }
        } else {
            if l.offset != [0.0; 2] {
                self.notes.add("Where a clip is moved to in the frame is left out: editors disagree on how this format says it. Its size and rotation are kept.");
            }
            if l.scale.is_some() || l.rotation != 0.0 {
                self.filter("Basic Motion", "basic", "motion", false, &[("scale", format!("{:.4}", l.scale.unwrap_or(100.0))), ("rotation", format!("{:.4}", l.rotation))]);
            }
            if l.opacity != 100.0 {
                self.filter("Opacity", "opacity", "motion", false, &[("opacity", format!("{:.4}", l.opacity))]);
            }
        }
        if group.len() > 1 {
            for (id, sound, track, index) in group {
                self.x.open("link", &[]);
                self.x.text("linkclipref", &[], id);
                self.x.text("mediatype", &[], if *sound { "audio" } else { "video" });
                self.x.text("trackindex", &[], track);
                self.x.text("clipindex", &[], index);
                self.x.close();
            }
        }
        self.x.close();
        if let Some((before, after)) = c.dissolve_out.filter(|d| next.is_none() && d.0 + d.1 > Time::ZERO) {
            self.dissolve(r, t.sound, c.end() - before, c.end() + after, "end-black");
        }
    }

    fn dissolve(&mut self, r: Rate, sound: bool, from: Time, to: Time, alignment: &str) {
        let (name, id, kind) = if sound { ("Cross Fade (+3dB)", "KGAudioTransCrossFade3dB", "audio") } else { ("Cross Dissolve", "Cross Dissolve", "video") };
        self.x.open("transitionitem", &[]);
        self.x.text("start", &[], frames(from, r));
        self.x.text("end", &[], frames(to, r));
        self.x.text("alignment", &[], alignment);
        self.rate(r);
        self.x.open("effect", &[]);
        self.x.text("name", &[], name);
        self.x.text("effectid", &[], id);
        self.x.text("effectcategory", &[], "Dissolve");
        self.x.text("effecttype", &[], "transition");
        self.x.text("mediatype", &[], kind);
        self.x.close();
        self.x.close();
    }

    fn filter(&mut self, name: &str, id: &str, category: &str, sound: bool, params: &[(&str, String)]) {
        self.x.open("filter", &[]);
        self.x.open("effect", &[]);
        self.x.text("name", &[], name);
        self.x.text("effectid", &[], id);
        self.x.text("effectcategory", &[], category);
        self.x.text("effecttype", &[], if sound && id != "timeremap" { "audiolevels" } else { "motion" });
        self.x.text("mediatype", &[], if sound { "audio" } else { "video" });
        for (k, v) in params {
            self.x.open("parameter", &[]);
            self.x.text("parameterid", &[], k);
            self.x.text("name", &[], k);
            self.x.text("value", &[], v);
            self.x.close();
        }
        self.x.close();
        self.x.close();
    }

    fn file(&mut self, i: usize) {
        let m = &self.cut.media[i];
        let id = format!("file-{}", i + 1);
        if std::mem::replace(&mut self.media[i], true) {
            return self.x.leaf("file", &[("id", &id)]);
        }
        let r = m.rate.unwrap_or(self.cut.sequences[0].rate);
        self.x.open("file", &[("id", &id)]);
        self.x.text("name", &[], &m.name);
        if let Some(p) = &m.path {
            self.x.text("pathurl", &[], to_url(p).replacen("file://", "file://localhost", 1));
        }
        self.rate(r);
        if let Some(d) = m.duration {
            self.x.text("duration", &[], frames(d, r));
        }
        self.timecode(m.start.unwrap_or(Time::ZERO), r);
        self.x.open("media", &[]);
        if m.video {
            self.x.open("video", &[]);
            if let Some(size) = m.size {
                self.picture(size, None);
            }
            self.x.close();
        }
        for n in &m.audio {
            self.x.open("audio", &[]);
            self.x.text("channelcount", &[], n);
            self.x.close();
        }
        self.x.close();
        self.x.close();
    }
}

// ---- reading ----------------------------------------------------------------

struct Reader<'a, 'n> {
    cut: Cut,
    notes: &'n mut Notes,
    /// Files and sequences by id: written in full once, then only named.
    files: HashMap<&'a str, usize>,
    sequences: HashMap<&'a str, usize>,
    /// Clip ids to link numbers.
    links: HashMap<&'a str, usize>,
    groups: usize,
}

pub fn read(s: &str, notes: &mut Notes) -> Result<Cut, String> {
    let doc = xml::parse(s)?;
    // The sequence, wherever it is: in a project's bin, or by itself.
    let main = doc.descendants().find(|n| n.has_tag_name("sequence") && child(*n, "media").is_some()).ok_or("There is no sequence in it.")?;
    let more = doc.descendants().filter(|n| n.has_tag_name("sequence") && child(*n, "media").is_some() && !n.ancestors().skip(1).any(|a| a.has_tag_name("sequence"))).count();
    if more > 1 {
        notes.add(format!("There are {more} sequences in it: the first came in."));
    }
    let mut r = Reader { cut: Cut::default(), notes, files: HashMap::new(), sequences: HashMap::new(), links: HashMap::new(), groups: 0 };
    // A file may be named before the place that describes it.
    for f in doc.descendants().filter(|n| n.has_tag_name("file") && (child(*n, "pathurl").is_some() || child(*n, "name").is_some())) {
        r.file(f);
    }
    r.sequence(main);
    Ok(r.cut)
}

fn rate(n: Node) -> Option<Rate> {
    let r = child(n, "rate")?;
    let base = number(r, "timebase").filter(|b| (1.0..=1000.0).contains(b))? as u32;
    Some(if is_true(text(r, "ntsc"), false) { Rate::new(base * 1000, 1001) } else { Rate::new(base, 1) })
}

fn frame(n: Node, tag: &str) -> Option<i64> {
    number(n, tag).filter(|v| v.abs() < 1e12).map(|v| v as i64)
}

impl<'a> Reader<'a, '_> {
    fn file(&mut self, n: Node<'a, '_>) -> usize {
        let id = n.attribute("id").unwrap_or("");
        if let Some(i) = self.files.get(id).filter(|_| !id.is_empty()) {
            return *i;
        }
        let path = text(n, "pathurl").filter(|p| !p.is_empty()).map(from_url);
        let name = text(n, "name").map(String::from).or_else(|| path.as_deref().map(|p| file_name(p).into())).unwrap_or_default();
        let r = rate(n);
        let m = child(n, "media");
        let video = m.and_then(|m| child(m, "video"));
        let size = video.and_then(|v| child(v, "samplecharacteristics")).and_then(|c| Some([number(c, "width")? as u32, number(c, "height")? as u32])).filter(|s| s[0] > 0 && s[1] > 0);
        let audio = m.into_iter().flat_map(|m| m.children()).filter(|c| c.has_tag_name("audio")).map(|a| number(a, "channelcount").unwrap_or(1.0).clamp(1.0, 64.0) as u16).collect();
        let tc = child(n, "timecode");
        let start = tc.and_then(|t| {
            let r = rate(t).or(r)?;
            frame(t, "frame").map(|f| at_frame(f, r)).or_else(|| Timecode::parse(text(t, "string")?, r))
        });
        self.cut.media.push(Media {
            name,
            path,
            duration: frame(n, "duration").zip(r).map(|(d, r)| at_frame(d, r)),
            // (In and out never count from the timecode.)
            start: Some(start.unwrap_or(Time::ZERO)),
            rate: r,
            size,
            video: video.is_some(),
            audio,
        });
        self.files.insert(id, self.cut.media.len() - 1);
        self.cut.media.len() - 1
    }

    fn sequence(&mut self, n: Node<'a, '_>) -> usize {
        let id = n.attribute("id").unwrap_or("");
        let i = self.cut.sequences.len();
        self.sequences.insert(id, i);
        let r = rate(n).unwrap_or(Rate::FPS_24);
        let start = child(n, "timecode").and_then(|t| frame(t, "frame")).map_or(Time::ZERO, |f| at_frame(f, r));
        self.cut.sequences.push(Seq { name: text(n, "name").unwrap_or("Sequence").into(), rate: r, start, ..Seq::default() });
        let media = child(n, "media");
        let video = media.and_then(|m| child(m, "video"));
        let size = video.and_then(|v| child(v, "format")).and_then(|f| child(f, "samplecharacteristics")).and_then(|c| Some([number(c, "width")? as u32, number(c, "height")? as u32]));
        let mut lanes = Vec::new();
        for (sound, part) in [(false, video), (true, media.and_then(|m| child(m, "audio")))] {
            for t in part.into_iter().flat_map(|p| p.children()).filter(|t| t.has_tag_name("track")) {
                let lane = self.track(t, r, sound);
                // The right channel of the track before it.
                let right = t.attribute("currentExplodedTrackIndex").is_some_and(|k| k != "0");
                let twin = lanes.last().is_some_and(|l: &Lane| l.sound && l.clips.len() == lane.clips.len() && l.clips.iter().zip(&lane.clips).all(|(a, b)| (a.start, a.duration, a.begins, &a.what) == (b.start, b.duration, b.begins, &b.what)));
                if sound && (right || (twin && !lane.clips.is_empty())) {
                    continue;
                }
                lanes.push(lane);
            }
        }
        for (k, sound) in [("V", false), ("A", true)] {
            lanes.iter_mut().filter(|l| l.sound == sound).enumerate().for_each(|(i, l)| l.name = format!("{k}{}", i + 1));
        }
        let marks = n.children().filter(|m| m.has_tag_name("marker")).filter_map(|m| {
            let at = frame(m, "in")?;
            let out = frame(m, "out").filter(|o| *o > at).unwrap_or(at);
            let s = |t| text(m, t).unwrap_or("").to_string();
            Some(Mark { time: at_frame(at, r), duration: at_frame(out - at, r), name: s("name"), comment: s("comment"), color: MarkerColor::Green })
        });
        let s = &mut self.cut.sequences[i];
        s.marks = marks.collect();
        s.tracks = lanes;
        s.size = size.filter(|s| s[0] > 0 && s[1] > 0).unwrap_or(s.size);
        i
    }

    fn track(&mut self, t: Node<'a, '_>, r: Rate, sound: bool) -> Lane {
        let mut clips: Vec<Clip> = Vec::new();
        let items: Vec<Node> = t.children().filter(|n| n.is_element()).collect();
        let span = |n: Node| Some((frame(n, "start")?, frame(n, "end")?));
        let is_dissolve = |n: &Node| n.has_tag_name("transitionitem");
        for (i, n) in items.iter().enumerate() {
            if n.has_tag_name("generatoritem") {
                self.notes.add("Generators (titles, solids, bars) of other editors are left out.");
            }
            if is_dissolve(n) && child(*n, "effect").and_then(|e| text(e, "effectid")).is_some_and(|e| !e.to_lowercase().contains("dissolve") && !e.to_lowercase().contains("fade")) {
                self.notes.add("Transitions other than dissolves came in as dissolves.");
            }
            if !n.has_tag_name("clipitem") {
                continue;
            }
            let Some((start, end)) = span(*n) else { continue };
            let before = i.checked_sub(1).map(|p| items[p]).filter(is_dissolve).and_then(span);
            let after = items.get(i + 1).copied().filter(is_dissolve).and_then(span);
            let (whole_start, whole_end) = (if start < 0 { before.map_or(0, |d| d.0) } else { start }, if end < 0 { after.map_or(0, |d| d.1) } else { end });
            let middle = |d: (i64, i64), n: Node| match text(n, "alignment") {
                Some("start" | "start-black") => d.0,
                Some("end" | "end-black") => d.1,
                _ => (d.0 + d.1) / 2,
            };
            // The cut lies within the dissolve.
            let head = before.filter(|_| start < 0).map(|d| middle(d, items[i - 1]));
            let tail = after.filter(|_| end < 0).map(|d| middle(d, items[i + 1]));
            let (from, to) = (head.unwrap_or(whole_start), tail.unwrap_or(whole_end));
            if to <= from {
                continue;
            }
            let Some(mut c) = self.clip(*n, r, sound, from - whole_start) else { continue };
            c.start = at_frame(from, r);
            c.duration = at_frame(to, r) - c.start;
            c.dissolve_in = head.zip(before).map(|(m, d)| (at_frame(m, r) - at_frame(d.0, r), at_frame(d.1, r) - at_frame(m, r)));
            let followed = items.get(i + 2).is_some_and(|n| n.has_tag_name("clipitem") && span(*n).is_some_and(|s| s.0 < 0));
            c.dissolve_out = tail.zip(after).filter(|_| !followed).map(|(m, d)| (at_frame(m, r) - at_frame(d.0, r), at_frame(d.1, r) - at_frame(m, r)));
            clips.push(c);
        }
        Lane { sound, name: String::new(), enabled: is_true(text(t, "enabled"), true), clips }
    }

    /// `skip`: how many frames into what the item says it begins.
    fn clip(&mut self, n: Node<'a, '_>, seq_rate: Rate, sound: bool, skip: i64) -> Option<Clip> {
        // Its own frames, which may not be the sequence's.
        let r = rate(n).unwrap_or(seq_rate);
        let (mut whole, what) = if let Some(f) = child(n, "file") {
            let i = self.file(f);
            let m = &mut self.cut.media[i];
            // Which stream the channel is in.
            let channel = child(n, "sourcetrack").and_then(|s| frame(s, "trackindex")).unwrap_or(1).max(1) as usize - 1;
            let mut stream = 0;
            if sound {
                if m.audio.is_empty() {
                    m.audio.push(2);
                }
                let mut left = channel;
                while stream + 1 < m.audio.len() && left >= m.audio[stream] as usize {
                    left -= m.audio[stream] as usize;
                    stream += 1;
                }
            } else {
                m.video = true;
            }
            (m.duration, What::Media { media: i, stream })
        } else if let Some(s) = child(n, "sequence") {
            let known = s.attribute("id").and_then(|id| self.sequences.get(id)).copied();
            let i = match known {
                Some(i) => i,
                None if child(s, "media").is_some() => self.sequence(s),
                None => return None,
            };
            (self.cut.sequences[i].tracks.iter().flat_map(|t| t.clips.iter().map(|c| c.end())).max(), What::Nest(i))
        } else {
            self.notes.add("Clips without a file are left out.");
            return None;
        };
        let mut look = Look::default();
        let mut speed = 1.0;
        for f in n.children().filter(|f| f.has_tag_name("filter")) {
            let Some(e) = child(f, "effect") else { continue };
            let param = |id: &str| e.children().find(|p| p.has_tag_name("parameter") && text(*p, "parameterid").is_some_and(|i| i.eq_ignore_ascii_case(id)));
            let value = |id: &str| param(id).and_then(|p| number(p, "value"));
            if param("scale").into_iter().chain(param("rotation")).chain(param("opacity")).chain(param("level")).any(|p| child(p, "keyframe").is_some()) {
                self.notes.add("Animated size, rotation, opacity and volume came in as they are at the start.");
            }
            match text(e, "effectid").unwrap_or("").to_lowercase().as_str() {
                "timeremap" => {
                    speed = value("speed").unwrap_or(100.0) / 100.0;
                    if is_true(param("reverse").and_then(|p| text(p, "value")), false) {
                        speed = -speed.abs();
                    }
                    if param("variablespeed").is_some_and(|p| matches!(text(p, "value"), Some("1" | "TRUE"))) {
                        self.notes.add("Speed ramps came in as one speed.");
                    }
                }
                "basic" => {
                    look.scale = value("scale").filter(|s| *s > 0.0);
                    look.rotation = value("rotation").unwrap_or(0.0);
                    let centre = param("center").and_then(|p| child(p, "value")).map(|v| (number(v, "horiz").unwrap_or(0.0), number(v, "vert").unwrap_or(0.0)));
                    if centre.is_some_and(|c| c.0.abs() + c.1.abs() > 1e-6) {
                        self.notes.add("Where a clip is moved to in the frame did not come in: editors disagree on how this format says it.");
                    }
                }
                "opacity" => look.opacity = value("opacity").unwrap_or(100.0).clamp(0.0, 100.0),
                "audiolevels" => look.volume_db = value("level").map_or(0.0, |l| if l > 0.0 { 20.0 * l.log10() } else { -96.0 }),
                _ => self.notes.add("Effects of other editors are left out."),
            }
        }
        let first = at_frame(frame(n, "in").unwrap_or(0) + skip, r);
        let scaled = |t: Time| Time::from_seconds_f64(t.as_seconds_f64() * speed.abs());
        let begins = match speed {
            1.0 | 0.0 => first,
            s if s < 0.0 => whole.take().unwrap_or(first) - scaled(first),
            _ => scaled(first),
        };
        let mut c = Clip::new(what, Time::ZERO, Time::ZERO, begins);
        c.retime = if speed == 1.0 { Retime::default() } else { at_speed(speed) };
        c.name = text(n, "name").unwrap_or("").into();
        c.enabled = is_true(text(n, "enabled"), true);
        c.look = look;
        c.link = self.link(n);
        Some(c)
    }

    fn link(&mut self, n: Node<'a, '_>) -> Option<usize> {
        let ids: Vec<&'a str> = n.children().filter(|l| l.has_tag_name("link")).filter_map(|l| text(l, "linkclipref")).chain(n.attribute("id")).collect();
        if ids.len() < 2 {
            return n.attribute("id").and_then(|i| self.links.get(i)).copied();
        }
        let g = ids.iter().find_map(|i| self.links.get(i)).copied().unwrap_or_else(|| {
            self.groups += 1;
            self.groups
        });
        ids.into_iter().for_each(|i| { self.links.insert(i, g); });
        Some(g)
    }
}
