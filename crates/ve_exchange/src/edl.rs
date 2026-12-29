//! EDL, CMX 3600: a list of events, each a stretch of a source at a place in
//! the edit, in timecode. One picture track; sound on four at most.
//!
//! Names do not fit in its eight-letter reels, so files are named in the
//! comments every conform reads (`* FROM CLIP NAME:`, `* SOURCE FILE:`).

use ve_time::{Rate, Time, Timecode};

use crate::*;

/// Edits begin at one o'clock, as is the custom.
const HOUR: i64 = 1;

pub fn write(cut: &Cut, notes: &mut Notes) -> String {
    let Some(s) = cut.sequences.first() else { return String::new() };
    let rate = s.rate;
    let drop = rate.is_drop_frame_rate();
    let tc = |t: Time| Timecode::from_time(t.round_to_frame(rate), rate, drop).to_string();
    let rec0 = if s.start > Time::ZERO { s.start } else { at_frame(HOUR * 3600 * rate.nominal_fps() as i64, rate) };
    let rec0 = if drop && s.start == Time::ZERO { Timecode::parse("01:00:00;00", rate).unwrap_or(rec0) } else { rec0 };
    let mut out = format!("TITLE: {}\nFCM: {}\n", named(&s.name, "Untitled").replace('\n', " "), if drop { "DROP FRAME" } else { "NON-DROP FRAME" });
    let picture = s.tracks.iter().filter(|t| !t.sound && !t.clips.is_empty()).collect::<Vec<_>>();
    if picture.len() > 1 {
        notes.add(format!("An EDL has one video track: {} is in it, the {} above are left out.", picture[0].name, picture.len() - 1));
    }
    let sound = s.tracks.iter().filter(|t| t.sound && !t.clips.is_empty()).collect::<Vec<_>>();
    if sound.len() > 4 {
        notes.add("An EDL has four audio tracks at most: the rest are left out.");
    }
    let lanes = picture.into_iter().take(1).map(|t| ("V".to_string(), t)).chain(sound.into_iter().take(4).enumerate().map(|(i, t)| (if i == 0 { "A".into() } else { format!("A{}", i + 1) }, t)));
    // What a clip shows from `a` to `b` (clip time), as source timecode.
    let source = |c: &Clip, a: Time, b: Time| {
        let first = match &c.what {
            What::Media { media, .. } => cut.media[*media].start.unwrap_or(Time::ZERO),
            _ => Time::ZERO,
        };
        let (x, y) = (c.begins + c.retime.offset(a), c.begins + c.retime.offset(b));
        // (A frame held is a frame long.)
        let (x, y) = if y < x { (y, x) } else { (x, y.max(x + rate.frame_duration())) };
        (tc(first + x.max(Time::ZERO)), tc(first + y.max(Time::ZERO)))
    };
    let mut events: Vec<(Time, String)> = Vec::new();
    for (channel, t) in lanes {
        for (i, c) in t.clips.iter().enumerate() {
            let reel = match &c.what {
                What::Media { .. } => "AX",
                What::Nest(_) => {
                    notes.add("Nested sequences are named in the EDL, but not taken apart: export them first, or use another format.");
                    "AX"
                }
                _ => {
                    notes.add("Titles, mattes and adjustment layers are left out of an EDL.");
                    continue;
                }
            };
            if c.look != Look::default() {
                notes.add("Size, position, opacity and volume are left out of an EDL.");
            }
            if c.remapped() {
                notes.add("Speed ramps are written as one speed, their average.");
            }
            let head = |ch: &str, how: &str, src: (String, String), rec: (Time, Time)| format!("{reel:<8} {ch:<5} {how:<8} {} {} {} {}\n", src.0, src.1, tc(rec0 + rec.0), tc(rec0 + rec.1));
            let mut e = String::new();
            // An event's dissolve is all after its start: what comes before
            // the cut is part of it.
            let next = t.clips.get(i + 1).filter(|n| n.start == c.end()).and_then(|n| n.dissolve_in).map_or(Time::ZERO, |d| d.0);
            let to = c.duration - next.min(c.duration);
            match c.dissolve_in {
                Some((before, after)) if before + after > Time::ZERO => {
                    let from = Time::ZERO - before;
                    let at = c.start - before;
                    match i.checked_sub(1).map(|p| &t.clips[p]).filter(|p| p.end() == c.start) {
                        Some(p) => {
                            let end = p.duration - before;
                            let one = source(p, end, end).0;
                            e.push_str(&head(&channel, "C", (one.clone(), one), (at, at)));
                        }
                        None => e.push_str(&format!("{:<8} {channel:<5} {:<8} {} {} {} {}\n", "BL", "C", tc(Time::ZERO), tc(Time::ZERO), tc(rec0 + at), tc(rec0 + at))),
                    }
                    e.push_str(&head(&channel, &format!("D    {:03}", frames(before + after, rate).min(999)), source(c, from, to), (at, c.start + to)));
                }
                _ => e.push_str(&head(&channel, "C", source(c, Time::ZERO, to), (c.start, c.start + to))),
            }
            if c.dissolve_out.is_some() {
                notes.add("Fades to black are left out of an EDL.");
            }
            if c.speed() != 1.0 {
                let first = source(c, Time::ZERO, to).0;
                e.push_str(&format!("M2   {reel:<8} {:06.1}                {first}\n", c.speed() * rate.nominal_fps() as f64));
            }
            let (name, path) = match &c.what {
                What::Media { media, .. } => (cut.media[*media].name.as_str(), cut.media[*media].path.as_deref()),
                What::Nest(n) => (cut.sequences[*n].name.as_str(), None),
                _ => ("", None),
            };
            e.push_str(&format!("* FROM CLIP NAME: {}\n", name.replace('\n', " ")));
            if let Some(p) = path {
                e.push_str(&format!("* SOURCE FILE: {p}\n"));
            }
            events.push((c.start, e));
        }
    }
    events.sort_by_key(|e| e.0);
    for (n, (_, e)) in events.iter().enumerate() {
        // Both lines of a dissolve are one event.
        for line in e.lines() {
            if line.starts_with(['*', 'M']) {
                out.push_str(&format!("{line}\n"));
            } else {
                out.push_str(&format!("{:03}  {line}\n", (n + 1) % 1000));
            }
        }
    }
    out
}

struct Event {
    channel: String,
    dissolve: Time,
    source: Time,
    source_end: Time,
    start: Time,
    end: Time,
    reel: String,
    name: Option<String>,
    file: Option<String>,
    /// Frames a second it plays at.
    speed: Option<f64>,
}

pub fn read(s: &str, rate: Rate, notes: &mut Notes) -> Result<Cut, String> {
    let mut title = String::new();
    let mut events: Vec<Event> = Vec::new();
    // The clip a dissolve comes from is named before the one it goes to.
    let mut to_name = false;
    for line in s.lines().map(str::trim) {
        let upper = line.to_uppercase();
        if let Some(t) = upper.strip_prefix("TITLE:") {
            title = line[line.len() - t.len()..].trim().to_string();
            continue;
        }
        if let (Some(rest), Some(e)) = (line.strip_prefix('*'), events.last_mut()) {
            let (key, value) = rest.split_once(':').map_or((rest, ""), |(k, v)| (k, v.trim()));
            let value = (!value.is_empty()).then(|| value.to_string());
            match key.trim().to_uppercase().as_str() {
                "FROM CLIP NAME" if !to_name => e.name = value.or(e.name.take()),
                "TO CLIP NAME" => {
                    e.name = value;
                    to_name = true;
                }
                "SOURCE FILE" | "FROM CLIP IS A STILL" | "FROM FILE" | "TO FILE" => e.file = value.or(e.file.take()),
                _ => {}
            }
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.first() == Some(&"M2") {
            // The speed is the second to last; the reel may have spaces.
            if let (Some(e), Some(v)) = (events.last_mut(), words.iter().rev().nth(1).and_then(|w| w.parse().ok())) {
                e.speed = Some(v);
            }
            continue;
        }
        let n = words.len();
        if n < 8 || !words[0].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let tcs: Vec<Time> = words[n - 4..].iter().filter_map(|w| Timecode::parse(w, rate)).collect();
        let [source, source_end, start, end] = tcs[..] else { continue };
        // "V C" or "V D 024" or "V W001 024".
        let (how, length) = if words[n - 5].chars().all(|c| c.is_ascii_digit()) { (words[n - 6], words[n - 5].parse().unwrap_or(0)) } else { (words[n - 5], 0) };
        let at = words.iter().rposition(|w| *w == how).unwrap_or(3);
        if at < 2 {
            continue;
        }
        if how.starts_with('W') || how.starts_with('K') {
            notes.add("Wipes and keys came in as dissolves.");
        }
        to_name = false;
        events.push(Event { channel: words[at - 1].to_uppercase(), dissolve: at_frame(length, rate), source, source_end, start, end, reel: words[1..at - 1].join(" "), name: None, file: None, speed: None });
    }
    // From the hour the first event is in: 01:00:00:00 is the start.
    let first = events.iter().filter(|e| e.end > e.start).map(|e| e.start).min().ok_or("There are no events in it.")?;
    let hour = at_frame(3600 * rate.nominal_fps() as i64, rate);
    let origin = if rate.is_drop_frame_rate() { Timecode::parse(&format!("{:02}:00:00;00", Timecode::from_time(first, rate, true).hours), rate).unwrap_or(Time::ZERO) } else { at_frame(frames(first, rate) / frames(hour, rate) * frames(hour, rate), rate) };
    let mut cut = Cut::default();
    let mut lanes: Vec<(String, Lane)> = Vec::new();
    let mut links = 0;
    for e in events.iter().filter(|e| e.end > e.start && e.reel != "BL") {
        // "B" and "AA/V" are picture and sound; "NONE" neither.
        let ch = e.channel.as_str();
        let mut on: Vec<String> = Vec::new();
        if ch.contains('V') || ch == "B" {
            on.push("V".into());
        }
        if ch == "B" || ch == "A" || ch == "A1" || ch.starts_with("A/") || ch.starts_with("AA") {
            on.push("A".into());
        }
        if ch.starts_with("AA") {
            on.push("A2".into());
        } else if let Some(n) = ch.strip_prefix('A').and_then(|c| c.trim_end_matches("/V").parse::<u32>().ok()).filter(|n| *n > 1) {
            on.push(format!("A{n}"));
        }
        let name = e.name.clone().or_else(|| e.file.as_deref().map(|f| file_name(f).to_string())).unwrap_or_else(|| e.reel.clone());
        let media = cut.media.iter().position(|m| m.name == name && m.path == e.file).unwrap_or_else(|| {
            cut.media.push(Media { name: name.clone(), path: e.file.clone(), ..Media::default() });
            cut.media.len() - 1
        });
        links += 1;
        let speed = e.speed.map(|v| v / rate.nominal_fps() as f64).filter(|v| v.is_finite());
        for lane in &on {
            let sound = lane.starts_with('A');
            let m = &mut cut.media[media];
            if sound { if m.audio.is_empty() { m.audio.push(2) } } else { m.video = true }
            let i = lanes.iter().position(|l| l.0 == *lane).unwrap_or_else(|| {
                lanes.push((lane.clone(), Lane { sound, name: if sound { format!("A{}", lane[1..].parse::<u32>().unwrap_or(1)) } else { "V1".into() }, enabled: true, clips: Vec::new() }));
                lanes.len() - 1
            });
            let mut c = Clip::new(What::Media { media, stream: 0 }, e.start - origin, e.end - e.start, e.source);
            if let Some(v) = speed {
                c.retime = at_speed(v);
                // Backwards it plays from the end of the stretch.
                if v < 0.0 {
                    c.begins = e.source_end - rate.frame_duration();
                }
            }
            c.name = name.clone();
            c.link = (on.len() > 1).then_some(links);
            if e.dissolve > Time::ZERO {
                c.dissolve_in = Some((Time::ZERO, e.dissolve));
            }
            lanes[i].1.clips.push(c);
        }
    }
    lanes.sort_by(|a, b| a.0.cmp(&b.0));
    cut.sequences.push(Seq { name: named(&title, "Imported EDL").into(), rate, start: origin, tracks: lanes.into_iter().map(|l| l.1).collect(), ..Seq::default() });
    Ok(cut)
}
