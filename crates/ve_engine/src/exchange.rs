//! Projects to and from other editors (`ve_exchange`): what of a sequence
//! has an equal there, where the media of an edit from there is on this
//! device, and in both directions what did not carry over.

use std::collections::HashMap;
use std::sync::Arc;

use ve_exchange::{Cut, Format, Lane, Look, Mark, Media, Notes, Seq, What};
use ve_model::*;
use ve_plugin_host::{intrinsic, Registry};
use ve_ports::Platform;
use ve_time::{Rate, Time, TimeRange};

use crate::{make_clip, make_generator_clip, make_sequence_clip, Command};

/// The largest file read: a feature's is a few tens of megabytes.
pub(crate) const MAX_BYTES: u64 = 256 << 20;

/// What is told after an import or an export: a line that sums it up, and
/// what is different on the other side.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub title: String,
    pub summary: String,
    pub notes: Vec<String>,
}

fn many(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// The first few of them.
fn some(names: &[String]) -> String {
    let first = names.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
    if names.len() > 4 { format!("{first} and {} more", names.len() - 4) } else { first }
}

// ---- out --------------------------------------------------------------------

struct Out<'a> {
    p: &'a Project,
    platform: &'a Platform,
    cut: Cut,
    media: HashMap<AssetId, usize>,
    /// Which sequence of the cut is which of the project's.
    order: Vec<SequenceId>,
    links: HashMap<LinkId, usize>,
    notes: Notes,
    /// Files that are not on this device.
    lost: Vec<String>,
}

/// The active sequence of `p`, and all it is made of.
pub(crate) fn cut_of(p: &Project, platform: &Platform) -> Option<(Cut, Notes)> {
    let main = p.active()?;
    let mut o = Out { p, platform, cut: Cut::default(), media: HashMap::new(), order: vec![main.id], links: HashMap::new(), notes: Notes::default(), lost: Vec::new() };
    // (Sequences met on the way are added to the list being gone through.)
    let mut i = 0;
    while i < o.order.len() {
        let s = p.sequences.get(&o.order[i])?.clone();
        let made = o.sequence(&s);
        o.cut.sequences.push(made);
        i += 1;
    }
    if !o.lost.is_empty() {
        let one = o.lost.len() == 1;
        o.notes.add(format!("{} {} not on this device ({}): the timeline refers to where {} last.", many(o.lost.len(), "file"), if one { "is" } else { "are" }, some(&o.lost), if one { "it was" } else { "they were" }));
    }
    Some((o.cut, o.notes))
}

/// The value of `e`'s parameter at its clip's start.
fn first(e: Option<&Arc<Effect>>, name: &str) -> Option<Value> {
    e?.params.get(name).map(|p| p.value_at(Time::ZERO))
}

fn float(v: Option<Value>, or: f64) -> f64 {
    if let Some(Value::Float(f)) = v { f } else { or }
}

fn pair(v: Option<Value>, or: [f64; 2]) -> [f64; 2] {
    if let Some(Value::Vec2(f)) = v { f } else { or }
}

/// How large `size` is shown, in percent, to fit `frame`.
fn fit(size: [f64; 2], frame: [f64; 2]) -> f64 {
    (frame[0] / size[0].max(1.0)).min(frame[1] / size[1].max(1.0)) * 100.0
}

impl Out<'_> {
    fn sequence(&mut self, s: &Sequence) -> Seq {
        let size = [s.format.width, s.format.height];
        let mut tracks = Vec::new();
        for t in &s.tracks {
            if t.kind == TrackKind::Caption {
                if !t.clips.is_empty() {
                    self.notes.add("Captions are left out: export them as a caption file (File > Export Captions…).");
                }
                continue;
            }
            let sound = t.kind == TrackKind::Audio;
            if sound && (t.volume_db != 0.0 || t.pan != 0.0) {
                self.notes.add("The track mixer's levels and pans are left out.");
            }
            let clips = t.clips.iter().map(|c| self.clip(c, sound, [size[0] as f64, size[1] as f64])).collect();
            tracks.push(Lane { sound, name: t.name.clone(), enabled: if sound { !t.muted } else { t.enabled }, clips });
        }
        // Pictures first, as the formats have them.
        tracks.sort_by_key(|t| t.sound);
        let marks = s.marks.markers.iter().map(|m| Mark { time: m.time, duration: m.duration, name: m.name.clone(), comment: m.comment.clone(), color: m.color }).collect();
        Seq { name: s.name.clone(), rate: s.format.rate, size, start: Time::ZERO, tracks, marks }
    }

    fn clip(&mut self, c: &Arc<Clip>, sound: bool, frame: [f64; 2]) -> ve_exchange::Clip {
        let of = |id: &str| c.effects.iter().find(|e| e.plugin.id == id && e.enabled);
        let (what, size) = match &c.source {
            ClipSource::Asset { asset, audio_stream } => {
                let i = self.media(*asset);
                let size = self.cut.media.get(i).and_then(|m| m.size).map_or(frame, |s| s.map(|v| v as f64));
                (What::Media { media: i, stream: *audio_stream as usize }, size)
            }
            ClipSource::Sequence { sequence, angle } => {
                if angle.is_some() {
                    self.notes.add("Multicam clips are written as nested sequences, without the angle chosen.");
                }
                let i = self.order.iter().position(|s| s == sequence).unwrap_or_else(|| {
                    self.order.push(*sequence);
                    self.order.len() - 1
                });
                (What::Nest(i), self.p.sequences.get(sequence).map_or(frame, |s| [s.format.width as f64, s.format.height as f64]))
            }
            ClipSource::Generator { plugin } => {
                let own = c.effects.iter().find(|e| e.plugin == *plugin);
                let text = |k: &str| if let Some(Value::Text(t)) = first(own, k) { t } else { String::new() };
                let color = if let Some(Value::Color(v)) = first(own, "color") { v } else { [1.0; 4] };
                let what = match plugin.id.as_str() {
                    intrinsic::TITLE => What::Title { text: text("text"), font: text("font"), size: float(first(own, "size"), 96.0), color },
                    intrinsic::COLOR_MATTE => What::Color(color),
                    _ => What::Other(c.name.clone()),
                };
                (what, frame)
            }
            ClipSource::Caption { text, .. } => (What::Other(text.clone()), frame),
        };
        let mut look = Look::default();
        if sound {
            look.volume_db = float(first(of(intrinsic::VOLUME), "level"), 0.0);
            if float(first(of(intrinsic::PANNER), "balance"), 0.0) != 0.0 {
                self.notes.add("Pan is left out.");
            }
        } else {
            let m = of(intrinsic::MOTION);
            let middle = |v: [f64; 2]| v.map(|x| x / 2.0);
            let (scale, turn) = (float(first(m, "scale"), 100.0), float(first(m, "rotation"), 0.0));
            let (at, anchor) = (pair(first(m, "position"), middle(frame)), pair(first(m, "anchor"), middle(size)));
            // Where the picture's middle comes to lie.
            let (sin, cos) = turn.to_radians().sin_cos();
            let from = [0, 1].map(|k| (size[k] / 2.0 - anchor[k]) * scale / 100.0);
            let put = [at[0] + from[0] * cos - from[1] * sin, at[1] + from[0] * sin + from[1] * cos];
            look.offset = [0, 1].map(|k| ((put[k] - frame[k] / 2.0) * 1000.0).round() / 1000.0 + 0.0);
            look.rotation = turn;
            look.scale = Some(scale).filter(|s| (s - fit(size, frame)).abs() > 0.02);
            look.opacity = float(first(of(intrinsic::OPACITY), "opacity"), 100.0);
            if let What::Title { .. } = what {
                let own = c.effects.iter().find(|e| e.plugin.id == intrinsic::TITLE);
                let p = pair(first(own, "position"), middle(frame));
                look.offset = [0, 1].map(|k| look.offset[k] + p[k] - frame[k] / 2.0);
            }
            if matches!(first(of(intrinsic::OPACITY), "blend"), Some(Value::Choice(n)) if n != 0) {
                self.notes.add("Blend modes are left out.");
            }
            if ["crop_left", "crop_top", "crop_right", "crop_bottom"].iter().any(|k| float(first(m, k), 0.0) != 0.0) {
                self.notes.add("Crops are left out.");
            }
        }
        for e in c.effects.iter().filter(|e| e.enabled) {
            let own = matches!(&c.source, ClipSource::Generator { plugin } if *plugin == e.plugin);
            let known = [intrinsic::MOTION, intrinsic::OPACITY, intrinsic::VOLUME, intrinsic::PANNER].contains(&e.plugin.id.as_str());
            if !own && !known {
                self.notes.add("Effects, grades and LUTs are left out: other editors do not have them.");
            }
            if !e.masks.is_empty() {
                self.notes.add("Masks are left out.");
            }
            if known && e.params.values().any(|p| matches!(p, Param::Animated(k) if k.len() > 1)) {
                self.notes.add("Animated size, position, rotation, opacity and volume are written as they are at the clip's start.");
            }
        }
        let retime = match &c.retime {
            Retime::Remap(k) => {
                let zero = c.retime.offset(Time::ZERO);
                Retime::Remap(k.iter().map(|k| RemapKey { offset: k.offset - zero, ..*k }).collect())
            }
            r => r.clone(),
        };
        let mut dissolve = |t: &Option<Arc<Transition>>| {
            t.as_ref().map(|t| {
                if ![intrinsic::DISSOLVE, intrinsic::CROSSFADE].contains(&t.plugin.id.as_str()) {
                    self.notes.add("Transitions other than dissolves are written as dissolves.");
                }
                (t.before, t.after)
            })
        };
        let (dissolve_in, dissolve_out) = (dissolve(&c.transition_in), dissolve(&c.transition_out));
        let links = self.links.len() + 1;
        ve_exchange::Clip {
            name: c.name.trim_end_matches(" [V]").trim_end_matches(" [A]").to_string(),
            what,
            start: c.timeline_start,
            duration: c.source_range.duration,
            begins: c.media_time(Time::ZERO),
            retime,
            enabled: c.enabled,
            dissolve_in,
            dissolve_out,
            look,
            link: c.link.map(|l| *self.links.entry(l).or_insert(links)),
        }
    }

    fn media(&mut self, id: AssetId) -> usize {
        if let Some(i) = self.media.get(&id) {
            return *i;
        }
        let mut m = Media::default();
        if let Some(a) = self.p.assets.get(&id) {
            m.name = a.name.clone();
            let file = self.platform.storage.resolve(&a.media).ok();
            m.path = file.as_ref().and_then(|f| f.path.as_ref()).map(|p| p.to_string_lossy().into_owned());
            if m.path.is_none() {
                // Where it was: the other side may have it there.
                m.path = a.media.0.strip_prefix("file:").map(String::from);
                self.lost.push(a.name.clone());
            }
            m.start = Some(file.and_then(|f| self.platform.media.timecode(&f)).unwrap_or(Time::ZERO));
            if let Some(i) = &a.info {
                m.duration = Some(i.duration);
                m.rate = i.video.as_ref().map(|v| v.rate);
                m.size = i.video.as_ref().map(|v| v.display_size().into());
                m.video = i.video.is_some();
                m.audio = i.audio.iter().map(|a| a.channels).collect();
            }
        }
        self.cut.media.push(m);
        self.media.insert(id, self.cut.media.len() - 1);
        self.cut.media.len() - 1
    }
}

// ---- in ---------------------------------------------------------------------

/// A media of a cut, on this device or not.
struct Here {
    asset: Arc<Asset>,
    new: bool,
    found: bool,
    /// The file's own timecode; and whether the edit may count from it (it
    /// does not say how the media counts).
    timecode: Option<Time>,
    counts: bool,
}

/// The edit that brings `cut` into `p`: its media into the bin, its sequences
/// beside the ones there are, the first opened. `folder`: where its file is,
/// for media beside it.
pub(crate) fn bring_in(cut: &Cut, notes: &mut Notes, p: &Project, platform: &Platform, plugins: &Registry, folder: Option<&std::path::Path>) -> (Command, Report) {
    let mut commands = Vec::new();
    let mut media: Vec<Here> = Vec::new();
    for (i, m) in cut.media.iter().enumerate() {
        let used: Vec<&ve_exchange::Clip> = clips(cut).filter(|c| matches!(c.what, What::Media { media, .. } if media == i)).collect();
        let h = find(m, &used, p, &media, platform, folder);
        if h.new && !used.is_empty() {
            commands.push(Command::AddAsset { asset: h.asset.clone() });
        }
        media.push(h);
    }
    let lost: Vec<String> = media.iter().zip(&cut.media).filter(|(h, _)| !h.found).map(|(_, m)| m.name.clone()).collect();
    // Nested ones first: a clip of a sequence needs it to be there.
    let mut done: HashMap<usize, Arc<Sequence>> = HashMap::new();
    let mut count = 0;
    build(0, cut, &media, plugins, notes, &mut done, &mut commands, &mut count, 0);
    if let Some(main) = done.get(&0) {
        commands.push(Command::SetActiveSequence { sequence: Some(main.id) });
    }
    let name = cut.sequences.first().map_or("", |s| s.name.as_str());
    let mut summary = format!("{} from {} came in as the sequence “{name}”.", many(count, "clip"), many(media.len(), "file"));
    if !lost.is_empty() {
        summary.push_str(&format!(" {} not found: {}. Select one in the bin and choose File > Link Media…; others in the same folder are then linked too.", if lost.len() == 1 { "1 file was".into() } else { format!("{} files were", lost.len()) }, some(&lost)));
    }
    (Command::Batch { label: "Import Timeline".into(), commands }, Report { title: "Timeline Imported".into(), summary, notes: std::mem::take(&mut notes.0) })
}

fn clips(cut: &Cut) -> impl Iterator<Item = &ve_exchange::Clip> {
    cut.sequences.iter().flat_map(|s| &s.tracks).flat_map(|t| &t.clips)
}

fn find(m: &Media, used: &[&ve_exchange::Clip], p: &Project, met: &[Here], platform: &Platform, folder: Option<&std::path::Path>) -> Here {
    let (storage, counts) = (&platform.storage, m.start.is_none());
    let there = |path: &str| storage.make_ref(path).ok().filter(|r| storage.resolve(r).is_ok());
    let last = |s: &str| s.rsplit(['/', '\\']).next().unwrap_or(s).to_string();
    let name = m.path.as_deref().map_or_else(|| m.name.clone(), last);
    let is = |name: &str| !name.is_empty() && name.eq_ignore_ascii_case(&self::file_name(m));
    // Where it says; beside the edit's own file, or in a folder there.
    let file = m.path.as_deref().and_then(there).or_else(|| {
        let folder = folder.filter(|_| !name.is_empty())?;
        let mut tail = std::path::PathBuf::from(&name);
        let mut found = there(&folder.join(&tail).to_string_lossy());
        // ("Media/Day 1/a.mov" of "/Volumes/Old Disk/Media/Day 1/a.mov".)
        let mut up = m.path.as_deref().unwrap_or("").rsplit(['/', '\\']).skip(1);
        while let (None, Some(d)) = (&found, up.next().filter(|d| !d.is_empty() && *d != ".." && !d.ends_with(':'))) {
            tail = std::path::Path::new(d).join(&tail);
            found = there(&folder.join(&tail).to_string_lossy());
        }
        found
    });
    let timecode = |r: &MediaRef| storage.resolve(r).ok().and_then(|f| platform.media.timecode(&f));
    let mut known = p.assets.values().chain(met.iter().map(|h| &h.asset));
    if let Some(r) = file {
        if let Some(a) = known.find(|a| a.media == r) {
            return Here { asset: a.clone(), new: false, found: true, timecode: timecode(&r), counts };
        }
        if let Ok(info) = storage.resolve(&r).map_err(drop).and_then(|f| platform.media.probe(&f).map_err(drop)) {
            let asset = Asset::new(storage.display_name(&r), r.clone(), Some(info));
            return Here { asset: Arc::new(asset), new: true, found: true, timecode: timecode(&r), counts };
        }
    }
    // In the bin under its name (the way on iPad: import the media first).
    // Of several, the one as long as it is to be.
    let mut same: Vec<&Arc<Asset>> = p.assets.values().filter(|a| is(&a.name) || is(&last(&a.media.0))).collect();
    let off = |a: &Asset| a.info.as_ref().zip(m.duration).map_or(Time::ZERO, |(i, d)| if i.duration > d { i.duration - d } else { d - i.duration });
    same.sort_by_key(|a| off(a));
    if let Some(a) = same.first() {
        let found = storage.resolve(&a.media).is_ok();
        return Here { asset: (*a).clone(), new: false, found, timecode: timecode(&a.media), counts };
    }
    // Offline: as the edit describes it, and long enough for what it shows.
    let need = used.iter().map(|c| c.begins + c.retime.extent(c.duration).1).max().unwrap_or(Time::ZERO);
    let rate = m.rate.unwrap_or(Rate::FPS_24);
    let [w, h] = m.size.unwrap_or([1920, 1080]);
    let sound = AudioStreamInfo { sample_rate: 48000, channels: 2, codec: String::new(), layout: String::new(), decodable: true };
    let info = MediaInfo {
        duration: m.duration.unwrap_or(Time::ZERO).max(need),
        video: m.video.then(|| VideoStreamInfo::new(w, h, rate, "")),
        audio: m.audio.iter().map(|n| AudioStreamInfo { channels: *n, ..sound.clone() }).collect(),
    };
    let at = m.path.clone().unwrap_or(name.clone());
    Here { asset: Arc::new(Asset::new(if name.is_empty() { "Unnamed media".into() } else { name }, MediaRef(format!("file:{at}")), Some(info))), new: true, found: false, timecode: None, counts }
}

/// What `m`'s file is called.
fn file_name(m: &Media) -> String {
    m.path.as_deref().unwrap_or(&m.name).rsplit(['/', '\\']).next().unwrap_or("").to_string()
}

#[allow(clippy::too_many_arguments)]
fn build(i: usize, cut: &Cut, media: &[Here], plugins: &Registry, notes: &mut Notes, done: &mut HashMap<usize, Arc<Sequence>>, commands: &mut Vec<Command>, count: &mut usize, deep: usize) {
    let Some(s) = cut.sequences.get(i).filter(|_| deep < 32) else { return };
    for c in s.tracks.iter().flat_map(|t| &t.clips) {
        if let What::Nest(n) = c.what {
            if !done.contains_key(&n) && n != i {
                build(n, cut, media, plugins, notes, done, commands, count, deep + 1);
            }
        }
    }
    let format = SequenceFormat { width: s.size[0].clamp(16, 16384), height: s.size[1].clamp(16, 16384), rate: s.rate, ..Default::default() };
    let mut links: HashMap<usize, LinkId> = HashMap::new();
    let mut tracks: Vec<Track> = Vec::new();
    for (kind, letter) in [(TrackKind::Video, "V"), (TrackKind::Audio, "A")] {
        let lanes: Vec<&Lane> = s.tracks.iter().filter(|l| l.kind() == kind).collect();
        for n in 0..lanes.len().max(1) {
            let mut t = Track::new(kind, format!("{letter}{}", n + 1));
            if let Some(l) = lanes.get(n) {
                (t.enabled, t.muted) = if kind == TrackKind::Audio { (true, !l.enabled) } else { (l.enabled, false) };
                for c in &l.clips {
                    if let Some(mut k) = clip(c, l.sound, &format, media, done, plugins, notes) {
                        k.link = c.link.map(|l| *links.entry(l).or_insert_with(LinkId::new));
                        *count += 1;
                        t.clips.push_back(Arc::new(k));
                    }
                }
                dissolves(&mut t, &l.clips);
            }
            tracks.push(t);
        }
    }
    let mut seq = Sequence::new(s.name.clone(), format, tracks);
    seq.marks.markers = s
        .marks
        .iter()
        .map(|m| Marker { id: MarkerId::new(), time: m.time.max(Time::ZERO), duration: m.duration.max(Time::ZERO), name: m.name.clone(), comment: m.comment.clone(), color: m.color, kind: MarkerKind::Comment })
        .collect();
    let mut sorted: Vec<Marker> = seq.marks.markers.iter().cloned().collect();
    sorted.sort_by_key(|m| m.time);
    seq.marks.markers = sorted.into_iter().collect();
    let seq = Arc::new(seq);
    commands.push(Command::AddSequence { sequence: seq.clone() });
    done.insert(i, seq);
}

fn clip(c: &ve_exchange::Clip, sound: bool, format: &SequenceFormat, media: &[Here], done: &HashMap<usize, Arc<Sequence>>, plugins: &Registry, notes: &mut Notes) -> Option<Clip> {
    let kind = if sound { TrackKind::Audio } else { TrackKind::Video };
    let mut begins = c.begins;
    let (mut k, limit) = match &c.what {
        What::Media { media: m, stream } => {
            let h = &media[*m];
            let info = h.asset.info.as_ref()?;
            if (sound && info.audio.is_empty()) || (!sound && info.video.is_none()) {
                notes.add(format!("{} has no {}: its clips there are left out.", h.asset.name, if sound { "sound" } else { "picture" }));
                return None;
            }
            // An edit that counts in timecode, of a file that has one.
            if let (true, Some(t)) = (h.counts, h.timecode) {
                if begins >= t {
                    begins -= t;
                }
            }
            let mut k = make_clip(plugins, format, &h.asset, kind, c.duration, None);
            k.source = ClipSource::Asset { asset: h.asset.id, audio_stream: (*stream).min(info.audio.len().saturating_sub(1)) as u32 };
            if !sound {
                k.source = ClipSource::Asset { asset: h.asset.id, audio_stream: 0 };
            }
            (k, Some(info.duration))
        }
        What::Nest(n) => (make_sequence_clip(plugins, format, done.get(n)?, kind, None), None),
        What::Title { text, font, size, color } => {
            let mut k = make_generator_clip(plugins, format, &intrinsic::plugin_ref(intrinsic::TITLE), c.duration)?;
            set(&mut k, intrinsic::TITLE, "text", Value::Text(text.clone()));
            set(&mut k, intrinsic::TITLE, "size", Value::Float(size.clamp(1.0, 1000.0)));
            set(&mut k, intrinsic::TITLE, "color", Value::Color(*color));
            if !font.is_empty() {
                set(&mut k, intrinsic::TITLE, "font", Value::Text(font.clone()));
            }
            let middle = [format.width as f64 / 2.0, format.height as f64 / 2.0];
            set(&mut k, intrinsic::TITLE, "position", Value::Vec2([middle[0] + c.look.offset[0], middle[1] + c.look.offset[1]]));
            (k, None)
        }
        What::Color(color) => {
            let mut k = make_generator_clip(plugins, format, &intrinsic::plugin_ref(intrinsic::COLOR_MATTE), c.duration)?;
            set(&mut k, intrinsic::COLOR_MATTE, "color", Value::Color(*color));
            (k, None)
        }
        What::Other(_) => return None,
    };
    k.timeline_start = c.start;
    k.source_range = TimeRange::new(begins, c.duration);
    k.retime = c.retime.clone();
    k.enabled = c.enabled;
    if let Some(limit) = limit {
        // Not a frame more than there is: others allow it, or round.
        let was = k.source_range.duration;
        within(&mut k, limit);
        if k.source_range.duration <= Time::ZERO {
            notes.add("Clips that show nothing of their media are left out.");
            return None;
        }
        if was - k.source_range.duration > format.rate.frame_to_time(2) {
            notes.add("Some clips were longer than their media, and end where it does.");
        }
    }
    let l = &c.look;
    if sound {
        set(&mut k, intrinsic::VOLUME, "level", Value::Float(l.volume_db.clamp(-96.0, 15.0)));
    } else {
        if let Some(s) = l.scale {
            set(&mut k, intrinsic::MOTION, "scale", Value::Float((s.clamp(0.0, 10000.0) * 100.0).round() / 100.0));
        }
        if !matches!(c.what, What::Title { .. }) {
            set(&mut k, intrinsic::MOTION, "position", Value::Vec2([format.width as f64 / 2.0 + l.offset[0], format.height as f64 / 2.0 + l.offset[1]]));
        }
        set(&mut k, intrinsic::MOTION, "rotation", Value::Float(l.rotation));
        set(&mut k, intrinsic::OPACITY, "opacity", Value::Float(l.opacity));
    }
    Some(k)
}

fn set(c: &mut Clip, effect: &str, param: &str, v: Value) {
    if let Some(e) = c.effects.iter_mut().find(|e| e.plugin.id == effect) {
        Arc::make_mut(e).params.insert(param.into(), Param::Constant(v));
    }
}

/// Keep what `c` shows within media `limit` long.
fn within(c: &mut Clip, limit: Time) {
    let last = limit - Time(1);
    match &mut c.retime {
        Retime::Speed(r) if r.num != 0 => {
            c.source_range.start = c.source_range.start.clamp_to(Time::ZERO, last.max(Time::ZERO));
            let start = c.source_range.start;
            let left = if r.num > 0 { limit - start } else { start + Time(1) };
            c.source_range.duration = c.source_range.duration.min(Ratio::new(r.den, r.num.abs()).apply(left));
        }
        Retime::Remap(keys) => {
            let start = c.source_range.start.clamp_to(Time::ZERO, last.max(Time::ZERO));
            c.source_range.start = start;
            keys.iter_mut().for_each(|k| k.offset = (start + k.offset).clamp_to(Time::ZERO, last.max(Time::ZERO)) - start);
        }
        _ => {}
    }
    let used = c.media_extent();
    if used.start < Time::ZERO || used.end() > limit {
        // (By a tick, from rounding a speed.)
        c.source_range.duration -= Time(2);
    }
}

/// The dissolves of `from` onto the clips of `t`, as long as there is room.
fn dissolves(t: &mut Track, from: &[ve_exchange::Clip]) {
    let plugin = intrinsic::plugin_ref(if t.kind == TrackKind::Audio { intrinsic::CROSSFADE } else { intrinsic::DISSOLVE });
    let make = |before: Time, after: Time| (before + after > Time::ZERO).then(|| Arc::new(Transition { id: EffectId::new(), plugin: plugin.clone(), before, after, params: Default::default() }));
    // How much of the clip before is free of its own dissolve in.
    let (mut free, mut end) = (Time::ZERO, Time::MAX);
    for i in 0..t.clips.len() {
        let mut c = (*t.clips[i]).clone();
        let was = from.iter().find(|x| x.start == c.timeline_start);
        let long = c.source_range.duration;
        let mut used = Time::ZERO;
        if let Some((before, after)) = was.and_then(|w| w.dissolve_in) {
            // (From nothing, there is nothing before it.)
            let before = if end == c.timeline_start { before.clamp_to(Time::ZERO, free) } else { Time::ZERO };
            used = after.clamp_to(Time::ZERO, long);
            c.transition_in = make(before, used);
        }
        let followed = t.clips.get(i + 1).is_some_and(|n| n.timeline_start == c.timeline_range().end());
        if let Some((before, _)) = was.and_then(|w| w.dissolve_out).filter(|_| !followed) {
            c.transition_out = make(before.clamp_to(Time::ZERO, long - used), Time::ZERO);
        }
        (free, end) = (long - used, c.timeline_range().end());
        t.clips[i] = Arc::new(c);
    }
}

pub(crate) fn exported(format: Format, name: &str, notes: Notes) -> Report {
    Report { title: "Timeline Exported".into(), summary: format!("{name} is written, as {}.", format.label()), notes: notes.0 }
}
