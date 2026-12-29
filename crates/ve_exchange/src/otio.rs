//! OpenTimelineIO: JSON, a stack of tracks of clips, gaps and transitions.
//!
//! What it has no words for — volume, titles, which clips belong together —
//! goes into the clips' metadata under our name, where only we look. Its
//! times are a number of frames and a rate; a clip's are its media's, counted
//! as the media counts itself (from its timecode).

use serde_json::{json, Value};
use ve_model::MarkerColor;
use ve_time::{Rate, Time};

use crate::*;

const OURS: &str = "ve";

fn rt(t: Time, rate: Rate) -> Value {
    let v = t.as_seconds_f64() * rate.as_f64();
    let whole = v.round();
    json!({"OTIO_SCHEMA": "RationalTime.1", "rate": rate.as_f64(), "value": if (v - whole).abs() < 1e-3 { whole } else { v }})
}

fn range(start: Time, duration: Time, rate: Rate, of: Rate) -> Value {
    json!({"OTIO_SCHEMA": "TimeRange.1", "start_time": rt(start, of), "duration": rt(duration, rate)})
}

const COLORS: [(&str, MarkerColor); 8] = [
    ("GREEN", MarkerColor::Green), ("RED", MarkerColor::Red), ("PURPLE", MarkerColor::Purple), ("ORANGE", MarkerColor::Orange),
    ("YELLOW", MarkerColor::Yellow), ("WHITE", MarkerColor::White), ("BLUE", MarkerColor::Blue), ("CYAN", MarkerColor::Cyan),
];

pub fn write(cut: &Cut, notes: &mut Notes) -> String {
    let Some(main) = cut.sequences.first() else { return String::new() };
    let mut tl = json!({
        "OTIO_SCHEMA": "Timeline.1",
        "name": main.name,
        "global_start_time": rt(main.start, main.rate),
        "metadata": {OURS: {"width": main.size[0], "height": main.size[1]}},
    });
    tl["tracks"] = stack(cut, 0, notes, 0);
    serde_json::to_string_pretty(&tl).unwrap_or_default()
}

fn stack(cut: &Cut, i: usize, notes: &mut Notes, deep: usize) -> Value {
    let s = &cut.sequences[i];
    let tracks: Vec<Value> = s.tracks.iter().map(|t| track(cut, s, t, notes, deep)).collect();
    let markers: Vec<Value> = s
        .marks
        .iter()
        .map(|m| {
            let color = COLORS.iter().find(|c| c.1 == m.color).map_or("GREEN", |c| c.0);
            json!({"OTIO_SCHEMA": "Marker.2", "name": m.name, "comment": m.comment, "color": color, "marked_range": range(m.time, m.duration, s.rate, s.rate), "metadata": {}})
        })
        .collect();
    json!({"OTIO_SCHEMA": "Stack.1", "name": s.name, "children": tracks, "markers": markers, "effects": [], "source_range": null, "metadata": {OURS: {"width": s.size[0], "height": s.size[1]}}})
}

fn track(cut: &Cut, s: &Seq, t: &Lane, notes: &mut Notes, deep: usize) -> Value {
    let dissolve = |(before, after): (Time, Time)| json!({"OTIO_SCHEMA": "Transition.1", "name": "Dissolve", "transition_type": "SMPTE_Dissolve", "in_offset": rt(before, s.rate), "out_offset": rt(after, s.rate), "metadata": {}});
    let mut children = Vec::new();
    let mut at = Time::ZERO;
    for c in &t.clips {
        if c.start > at {
            children.push(json!({"OTIO_SCHEMA": "Gap.1", "name": "", "source_range": range(Time::ZERO, c.start - at, s.rate, s.rate), "effects": [], "markers": [], "metadata": {}}));
        }
        children.extend(c.dissolve_in.map(dissolve));
        children.push(clip(cut, s, c, notes, deep));
        children.extend(c.dissolve_out.map(dissolve));
        at = c.end();
    }
    json!({"OTIO_SCHEMA": "Track.1", "name": t.name, "kind": if t.sound { "Audio" } else { "Video" }, "enabled": t.enabled, "children": children, "source_range": null, "effects": [], "markers": [], "metadata": {}})
}

fn clip(cut: &Cut, s: &Seq, c: &Clip, notes: &mut Notes, deep: usize) -> Value {
    let speed = c.speed();
    if c.remapped() {
        notes.add("Speed ramps are written as one speed, their average.");
    }
    let effects = match speed {
        1.0 => json!([]),
        0.0 => json!([{"OTIO_SCHEMA": "FreezeFrame.1", "name": "Freeze", "effect_name": "FreezeFrame", "time_scalar": 0.0, "metadata": {}}]),
        v => json!([{"OTIO_SCHEMA": "LinearTimeWarp.1", "name": "Speed", "effect_name": "LinearTimeWarp", "time_scalar": v, "metadata": {}}]),
    };
    let l = &c.look;
    let mut ours = json!({"opacity": l.opacity, "volume_db": l.volume_db, "offset": l.offset, "scale": l.scale, "rotation": l.rotation, "link": c.link});
    let mut start = c.begins;
    let mut of = s.rate;
    let mut reference = json!({"OTIO_SCHEMA": "MissingReference.1", "name": c.name, "available_range": null, "metadata": {}});
    match &c.what {
        What::Media { media, stream } => {
            ours["stream"] = json!(stream);
            let m = &cut.media[*media];
            of = m.rate.unwrap_or(s.rate);
            let first = m.start.unwrap_or(Time::ZERO);
            start += first;
            let available = m.duration.map_or(Value::Null, |d| range(first, d, of, of));
            reference["available_range"] = available;
            reference["name"] = json!(m.name);
            if let Some(p) = &m.path {
                reference["OTIO_SCHEMA"] = json!("ExternalReference.1");
                reference["target_url"] = json!(to_url(p));
            }
        }
        What::Nest(i) if deep < 16 => {
            let mut v = stack(cut, *i, notes, deep + 1);
            v["name"] = json!(c.name);
            v["source_range"] = range(c.begins, c.duration, s.rate, s.rate);
            v["effects"] = effects;
            v["enabled"] = json!(c.enabled);
            v["metadata"][OURS]["clip"] = ours;
            v["metadata"][OURS]["sequence"] = json!(cut.sequences[*i].name);
            return v;
        }
        What::Nest(_) => {}
        What::Title { text, font, size, color } => {
            notes.add("Titles and colour mattes come back in this app; other editors show a gap.");
            ours["title"] = json!({"text": text, "font": font, "size": size, "color": color});
        }
        What::Color(color) => {
            notes.add("Titles and colour mattes come back in this app; other editors show a gap.");
            ours["matte"] = json!(color);
        }
        What::Other(name) => notes.add(format!("{name} is left out: other editors have nothing like it.")),
    }
    if *l != Look::default() {
        notes.add("Size, position, opacity and volume come back in this app; other editors do not read them from OpenTimelineIO.");
    }
    json!({
        "OTIO_SCHEMA": "Clip.2", "name": c.name, "enabled": c.enabled, "source_range": range(start, c.duration, s.rate, of),
        "media_references": {"DEFAULT_MEDIA": reference}, "active_media_reference_key": "DEFAULT_MEDIA",
        "effects": effects, "markers": [], "metadata": {OURS: ours},
    })
}

// ---- reading ----------------------------------------------------------------

struct Reader<'a> {
    cut: Cut,
    notes: &'a mut Notes,
    links: usize,
}

fn schema(v: &Value) -> &str {
    v["OTIO_SCHEMA"].as_str().unwrap_or("").split('.').next().unwrap_or("")
}

fn time(v: &Value) -> Option<Time> {
    let rate = rate_of(v["rate"].as_f64()?)?;
    let n = v["value"].as_f64().filter(|n| n.is_finite() && n.abs() < 1e12)?;
    Some(if n.fract() == 0.0 { at_frame(n as i64, rate) } else { Time::from_seconds_f64(n / rate.as_f64()) })
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

pub fn read(s: &str, notes: &mut Notes) -> Result<Cut, String> {
    let v: Value = serde_json::from_str(s).map_err(|e| format!("The file is damaged: {e}"))?;
    let mut r = Reader { cut: Cut::default(), notes, links: 0 };
    let tl = match schema(&v) {
        // A bin of things: its first timeline.
        "SerializableCollection" => v["children"].as_array().and_then(|c| c.iter().find(|c| schema(c) == "Timeline")).ok_or("There is no timeline in it.")?,
        "Timeline" => &v,
        _ => return Err("This is not an OpenTimelineIO timeline.".into()),
    };
    r.sequence(&tl["tracks"], &text(&tl["name"]), 0);
    if let Some(m) = r.cut.sequences.first_mut() {
        m.start = time(&tl["global_start_time"]).unwrap_or(Time::ZERO);
    }
    Ok(r.cut)
}

/// The first rate anything in `v` is timed at: a stack has none of its own.
fn first_rate(v: &Value) -> Option<Rate> {
    let own = &v["source_range"]["duration"]["rate"];
    own.as_f64().and_then(rate_of).or_else(|| v["children"].as_array()?.iter().find_map(first_rate))
}

impl Reader<'_> {
    /// Read a stack as a sequence; returns which.
    fn sequence(&mut self, v: &Value, name: &str, deep: usize) -> usize {
        let i = self.cut.sequences.len();
        let size = |k: &str, d| v["metadata"][OURS][k].as_u64().map_or(d, |n| n as u32);
        let s = Seq { name: name.into(), rate: first_rate(v).unwrap_or(Rate::FPS_24), size: [size("width", 1920), size("height", 1080)], ..Seq::default() };
        self.cut.sequences.push(s);
        let mut tracks = Vec::new();
        for t in v["children"].as_array().into_iter().flatten() {
            match schema(t) {
                "Track" => tracks.push(self.track(t, deep)),
                // A clip straight in a stack is a track of one.
                _ => tracks.push(self.track(&json!({"kind": "Video", "children": [t]}), deep)),
            }
        }
        let marks = v["markers"].as_array().into_iter().flatten().filter_map(|m| {
            let at = &m["marked_range"];
            Some(Mark {
                time: time(&at["start_time"])?,
                duration: time(&at["duration"]).unwrap_or(Time::ZERO),
                name: text(&m["name"]),
                comment: text(&m["comment"]),
                color: COLORS.iter().find(|c| Some(c.0) == m["color"].as_str()).map_or(MarkerColor::Green, |c| c.1),
            })
        });
        self.cut.sequences[i].marks = marks.collect();
        self.cut.sequences[i].tracks = tracks;
        i
    }

    fn track(&mut self, t: &Value, deep: usize) -> Lane {
        let sound = t["kind"].as_str() == Some("Audio");
        let mut clips: Vec<Clip> = Vec::new();
        let mut at = Time::ZERO;
        let mut dissolve: Option<(Time, Time)> = None;
        for c in t["children"].as_array().into_iter().flatten() {
            if schema(c) == "Transition" {
                if c["transition_type"].as_str().is_some_and(|t| t != "SMPTE_Dissolve") {
                    self.notes.add("Transitions other than dissolves came in as dissolves.");
                }
                dissolve = Some((time(&c["in_offset"]).unwrap_or(Time::ZERO), time(&c["out_offset"]).unwrap_or(Time::ZERO)));
                continue;
            }
            let duration = time(&c["source_range"]["duration"]).or_else(|| time(&reference(c)["available_range"]["duration"])).unwrap_or(Time::ZERO);
            let made = if schema(c) == "Gap" { None } else { self.clip(c, at, duration, sound, deep) };
            match made {
                Some(mut k) => {
                    k.dissolve_in = dissolve.take();
                    clips.push(k);
                }
                // Into nothing: the clip before fades out.
                None => {
                    if let (Some(d), Some(last)) = (dissolve.take(), clips.last_mut()) {
                        last.dissolve_out = Some(d);
                    }
                }
            }
            at += duration;
        }
        if let (Some(d), Some(last)) = (dissolve, clips.last_mut()) {
            last.dissolve_out = Some(d);
        }
        Lane { sound, name: text(&t["name"]), enabled: t["enabled"].as_bool().unwrap_or(true), clips }
    }

    fn clip(&mut self, c: &Value, at: Time, duration: Time, sound: bool, deep: usize) -> Option<Clip> {
        let from = time(&c["source_range"]["start_time"]);
        let mut ours = &c["metadata"][OURS];
        let what = match schema(c) {
            "Clip" => {
                let m = reference(c);
                if let Some(t) = ours["title"].as_object() {
                    let color = floats::<4>(&t["color"]).unwrap_or([1.0; 4]).map(|v| v as f32);
                    What::Title { text: text(&t["text"]), font: text(&t["font"]), size: t["size"].as_f64().unwrap_or(96.0), color }
                } else if let Some(m) = floats::<4>(&ours["matte"]) {
                    What::Color(m.map(|v| v as f32))
                } else if schema(m) == "GeneratorReference" {
                    self.notes.add("Generators (bars, titles, solids) of other editors are left out.");
                    return None;
                } else {
                    What::Media { media: self.media(c, m, sound), stream: ours["stream"].as_u64().unwrap_or(0) as usize }
                }
            }
            "Stack" | "Track" if deep < 16 => {
                ours = &ours["clip"];
                let name = c["metadata"][OURS]["sequence"].as_str().or(c["name"].as_str()).unwrap_or("Nested").to_string();
                let whole = if schema(c) == "Track" { json!({"children": [c]}) } else { c.clone() };
                What::Nest(self.sequence(&whole, &name, deep + 1))
            }
            other => {
                self.notes.add(format!("Something this app does not know ({other}) is left out."));
                return None;
            }
        };
        let first = match &what {
            What::Media { media, .. } => self.cut.media[*media].start.unwrap_or(Time::ZERO),
            _ => Time::ZERO,
        };
        let mut k = Clip::new(what, at, duration, from.map_or(Time::ZERO, |f| f - first));
        k.name = text(&c["name"]);
        k.enabled = c["enabled"].as_bool().unwrap_or(true);
        for e in c["effects"].as_array().into_iter().flatten() {
            match schema(e) {
                "FreezeFrame" => k.retime = freeze(),
                "LinearTimeWarp" => k.retime = at_speed(e["time_scalar"].as_f64().filter(|v| v.is_finite()).unwrap_or(1.0)),
                _ => self.notes.add("Effects of other editors are left out."),
            }
        }
        let n = |key: &str, d: f64| ours[key].as_f64().unwrap_or(d);
        k.look = Look { opacity: n("opacity", 100.0), volume_db: n("volume_db", 0.0), offset: floats(&ours["offset"]).unwrap_or([0.0; 2]), scale: ours["scale"].as_f64(), rotation: n("rotation", 0.0) };
        k.link = ours["link"].as_u64().map(|l| l as usize);
        self.links = self.links.max(k.link.unwrap_or(0));
        Some(k)
    }

    /// The media `m` refers to: the one already met, or new.
    fn media(&mut self, c: &Value, m: &Value, sound: bool) -> usize {
        let path = m["target_url"].as_str().map(from_url);
        let name = path.as_deref().map(file_name).or(m["name"].as_str()).filter(|n| !n.is_empty()).map_or_else(|| text(&c["name"]), String::from);
        let i = self.cut.media.iter().position(|x| x.path == path && x.name == name).unwrap_or_else(|| {
            let a = &m["available_range"];
            let rate = a["duration"]["rate"].as_f64().and_then(rate_of);
            self.cut.media.push(Media { name, path, duration: time(&a["duration"]), start: time(&a["start_time"]), rate, ..Media::default() });
            self.cut.media.len() - 1
        });
        let x = &mut self.cut.media[i];
        if sound {
            let n = c["metadata"][OURS]["stream"].as_u64().unwrap_or(0) as usize + 1;
            if n <= 64 && x.audio.len() < n {
                x.audio.resize(n, 2);
            }
        } else {
            x.video = true;
        }
        i
    }
}

fn reference(c: &Value) -> &Value {
    let key = c["active_media_reference_key"].as_str().unwrap_or("DEFAULT_MEDIA");
    c["media_references"].get(key).unwrap_or(&c["media_reference"])
}

fn floats<const N: usize>(v: &Value) -> Option<[f64; N]> {
    let a: Vec<f64> = v.as_array()?.iter().filter_map(Value::as_f64).collect();
    a.try_into().ok()
}
