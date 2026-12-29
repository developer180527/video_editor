//! Timelines to and from other editors, as text.
//!
//! Every format is read into, and written from, one plain description of an
//! edit ([`Cut`]) that knows nothing of files, plugins or projects: what lies
//! where, showing which part of what. `ve_engine::exchange` turns that into a
//! project's sequences and back.
//!
//! | | read by | carries |
//! |---|---|---|
//! | [`Format::Otio`] | Resolve, Premiere, Avid, tools | cuts, speed, dissolves, nests |
//! | [`Format::Fcpxml`] | Final Cut Pro, Resolve | that, and looks, titles, remaps |
//! | [`Format::Fcp7`] | Premiere, Resolve, Avid | that, less remaps and titles |
//! | [`Format::Edl`] | everything | one picture track's cuts, dissolves, speed |
//!
//! What a format cannot say is left out and said so, in words for the user
//! ([`Notes`]): nothing is lost silently.

mod edl;
mod fcp7;
mod fcpxml;
mod otio;
mod xml;

use ve_model::{MarkerColor, Ratio, Retime, TrackKind};
use ve_time::{Rate, Time};

/// An edit: its media, and its sequences — the edit itself, then any nested
/// in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cut {
    pub media: Vec<Media>,
    pub sequences: Vec<Seq>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    pub name: String,
    pub path: Option<String>,
    pub duration: Option<Time>,
    /// The timecode of its first frame. `None`: the format did not say, and
    /// the clips' [`Clip::begins`] may count from it.
    pub start: Option<Time>,
    pub rate: Option<Rate>,
    pub size: Option<[u32; 2]>,
    pub video: bool,
    /// The channels of each audio stream.
    pub audio: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Seq {
    pub name: String,
    pub rate: Rate,
    pub size: [u32; 2],
    /// The timecode of its start.
    pub start: Time,
    /// V1 first, then A1 on.
    pub tracks: Vec<Lane>,
    pub marks: Vec<Mark>,
}

impl Default for Seq {
    fn default() -> Self {
        Seq { name: String::new(), rate: Rate::FPS_24, size: [1920, 1080], start: Time::ZERO, tracks: Vec::new(), marks: Vec::new() }
    }
}

/// A track of picture or sound.
#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    pub sound: bool,
    pub name: String,
    pub enabled: bool,
    /// In order, apart.
    pub clips: Vec<Clip>,
}

impl Lane {
    pub fn kind(&self) -> TrackKind {
        if self.sound { TrackKind::Audio } else { TrackKind::Video }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub time: Time,
    pub duration: Time,
    pub name: String,
    pub comment: String,
    pub color: MarkerColor,
}

#[derive(Clone, Debug, PartialEq)]
pub enum What {
    /// `stream`: which of its audio streams, for sound.
    Media { media: usize, stream: usize },
    /// Another of the cut's sequences.
    Nest(usize),
    Title { text: String, font: String, size: f64, color: [f32; 4] },
    /// One colour, display-encoded.
    Color([f32; 4]),
    /// Something with no equal elsewhere, by name.
    Other(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub name: String,
    pub what: What,
    pub start: Time,
    pub duration: Time,
    /// Which moment of its media its first frame shows, from the media's own
    /// first frame.
    pub begins: Time,
    pub retime: Retime,
    pub enabled: bool,
    /// A dissolve at its head: how long before its start, and after. From
    /// the clip before, or from nothing.
    pub dissolve_in: Option<(Time, Time)>,
    /// A fade at its end, to nothing.
    pub dissolve_out: Option<(Time, Time)>,
    pub look: Look,
    /// Clips with the same number belong together.
    pub link: Option<usize>,
}

impl Clip {
    pub fn new(what: What, start: Time, duration: Time, begins: Time) -> Clip {
        Clip { name: String::new(), what, start, duration, begins, retime: Retime::default(), enabled: true, dissolve_in: None, dissolve_out: None, look: Look::default(), link: None }
    }

    pub fn end(&self) -> Time {
        self.start + self.duration
    }

    /// Its speed as one number: exact when constant, else on average.
    /// Backwards below zero; a freeze is zero.
    fn speed(&self) -> f64 {
        match &self.retime {
            Retime::Speed(r) => r.as_f64(),
            r => {
                let d = self.duration.as_seconds_f64();
                if d > 0.0 { (r.offset(self.duration) - r.offset(Time::ZERO)).as_seconds_f64() / d } else { 1.0 }
            }
        }
    }

    fn remapped(&self) -> bool {
        matches!(self.retime, Retime::Remap(_)) && self.speed() != 0.0
    }
}

/// How a clip is shown, or heard.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    /// Percent.
    pub opacity: f64,
    pub volume_db: f64,
    /// Its middle, right of and below the frame's, in the sequence's pixels.
    pub offset: [f64; 2],
    /// Percent of its own size. `None`: as large as fits the frame.
    pub scale: Option<f64>,
    /// Degrees, clockwise.
    pub rotation: f64,
}

impl Default for Look {
    fn default() -> Self {
        Look { opacity: 100.0, volume_db: 0.0, offset: [0.0; 2], scale: None, rotation: 0.0 }
    }
}

/// What did not carry over, each said once.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Notes(pub Vec<String>);

impl Notes {
    pub fn add(&mut self, s: impl Into<String>) {
        let s = s.into();
        if !self.0.contains(&s) {
            self.0.push(s);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Otio,
    Fcpxml,
    Fcp7,
    Edl,
}

impl Format {
    pub const ALL: [Format; 4] = [Format::Fcp7, Format::Fcpxml, Format::Otio, Format::Edl];

    pub fn label(self) -> &'static str {
        match self {
            Format::Otio => "OpenTimelineIO",
            Format::Fcpxml => "Final Cut Pro XML",
            Format::Fcp7 => "Premiere XML (Final Cut Pro 7)",
            Format::Edl => "EDL (CMX 3600)",
        }
    }

    /// Who it is for, and what it does not take along.
    pub fn about(self) -> &'static str {
        match self {
            Format::Otio => "For Premiere Pro, DaVinci Resolve and pipeline tools. Cuts, speed, dissolves and nested sequences.",
            Format::Fcpxml => "For Final Cut Pro and DaVinci Resolve. Also size, position, opacity, volume, titles and speed ramps.",
            Format::Fcp7 => "For Premiere Pro, DaVinci Resolve and Avid. Also size, rotation, opacity and volume.",
            Format::Edl => "For anything. The cuts, dissolves and speeds of the lowest video track, and up to four audio tracks.",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Otio => "otio",
            Format::Fcpxml => "fcpxml",
            Format::Fcp7 => "xml",
            Format::Edl => "edl",
        }
    }

    /// The format of a file called `name`, if it is one of these.
    pub fn of_file(name: &str) -> Option<Format> {
        let ext = name.rsplit_once('.')?.1.to_lowercase();
        Format::ALL.into_iter().find(|f| f.extension() == ext)
    }
}

/// Write `cut` as `format`.
pub fn write(cut: &Cut, format: Format) -> (String, Notes) {
    let mut notes = Notes::default();
    let text = match format {
        Format::Otio => otio::write(cut, &mut notes),
        Format::Fcpxml => fcpxml::write(cut, &mut notes),
        Format::Fcp7 => fcp7::write(cut, &mut notes),
        Format::Edl => edl::write(cut, &mut notes),
    };
    (text, notes)
}

/// Read a file of one of the formats: by what is in it (both kinds of Final
/// Cut XML get called `.xml`), or as `format` if that does not tell.
/// `rate`: an EDL's frames count at this, as it does not say.
pub fn read(text: &str, format: Format, rate: Rate) -> Result<(Cut, Notes), String> {
    let mut notes = Notes::default();
    let head: String = text.chars().take(2000).collect();
    let format = if head.contains("<fcpxml") {
        Format::Fcpxml
    } else if head.contains("<xmeml") {
        Format::Fcp7
    } else if head.contains("OTIO_SCHEMA") {
        Format::Otio
    } else {
        format
    };
    let mut cut = match format {
        Format::Otio => otio::read(text, &mut notes),
        Format::Fcpxml => fcpxml::read(text, &mut notes),
        Format::Fcp7 => fcp7::read(text, &mut notes),
        Format::Edl => edl::read(text, rate, &mut notes),
    }?;
    for s in &mut cut.sequences {
        s.tracks.iter_mut().for_each(tidy);
        s.tracks.retain(|t| !t.clips.is_empty());
        // Pictures first.
        s.tracks.sort_by_key(|t| t.sound);
    }
    if cut.sequences.first().is_none_or(|s| s.tracks.is_empty()) {
        return Err("There is no edit in it.".into());
    }
    Ok((cut, notes))
}

/// Clips in order and apart: rounding elsewhere can lay two a hair over each
/// other.
fn tidy(t: &mut Lane) {
    t.clips.retain(|c| c.duration > Time::ZERO && c.start >= Time::ZERO);
    t.clips.sort_by_key(|c| c.start);
    for i in 1..t.clips.len() {
        let next = t.clips[i].start;
        if t.clips[i - 1].end() > next {
            t.clips[i - 1].duration = next - t.clips[i - 1].start;
        }
    }
    t.clips.retain(|c| c.duration > Time::ZERO);
}

/// `t` in whole frames, to the nearest.
fn frames(t: Time, rate: Rate) -> i64 {
    if t < Time::ZERO { -(Time::ZERO - t).round_to_frame(rate).to_frame(rate) } else { t.round_to_frame(rate).to_frame(rate) }
}

fn at_frame(n: i64, rate: Rate) -> Time {
    if n < 0 { Time::ZERO - rate.frame_to_time(-n) } else { rate.frame_to_time(n) }
}

/// The rate `fps` stands for: 23.976 is 24000/1001.
fn rate_of(fps: f64) -> Option<Rate> {
    const KNOWN: [Rate; 12] = [
        Rate::FPS_23_976, Rate::FPS_24, Rate::FPS_25, Rate::FPS_29_97, Rate::FPS_30, Rate::new(48000, 1001), Rate::new(48, 1), Rate::FPS_50, Rate::FPS_59_94, Rate::FPS_60,
        Rate::new(120000, 1001), Rate::new(120, 1),
    ];
    if !fps.is_finite() || fps <= 0.0 || fps > 1e6 {
        return None;
    }
    let near = KNOWN.into_iter().min_by(|a, b| (a.as_f64() - fps).abs().total_cmp(&(b.as_f64() - fps).abs()))?;
    Some(if (near.as_f64() - fps).abs() < 0.006 { near } else { Rate::new((fps * 1000.0).round().max(1.0) as u32, 1000) })
}

/// A speed as an exact ratio: to a ten-thousandth, or the fraction it is.
fn ratio(speed: f64) -> Ratio {
    for den in 1..=1001i64 {
        let num = (speed * den as f64).round();
        if num != 0.0 && (num / den as f64 - speed).abs() < 1e-7 {
            return Ratio::new(num as i64, den);
        }
    }
    Ratio::new(((speed * 10000.0).round() as i64).max(1), 10000)
}

/// Held on one frame.
fn freeze() -> Retime {
    Retime::Remap(vec![ve_model::RemapKey { time: Time::ZERO, offset: Time::ZERO }])
}

/// At `speed` all through.
fn at_speed(speed: f64) -> Retime {
    if speed == 0.0 { freeze() } else { Retime::Speed(if speed < 0.0 { let r = ratio(-speed); Ratio::new(-r.num, r.den) } else { ratio(speed) }) }
}

/// A file as a URL: `file:///Volumes/My%20Disk/a.mov`.
fn to_url(path: &str) -> String {
    let p = path.replace('\\', "/");
    let mut out = String::from("file://");
    if !p.starts_with('/') {
        out.push('/');
    }
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The path of a file URL, or of what is a path already.
fn from_url(url: &str) -> String {
    let Some(p) = url.strip_prefix("file://") else { return url.to_string() };
    let p = p.strip_prefix("localhost").unwrap_or(p).as_bytes();
    let mut out = Vec::with_capacity(p.len());
    let mut i = 0;
    while i < p.len() {
        let hex = p.get(i + 1..i + 3).filter(|_| p[i] == b'%').and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match hex {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(p[i]);
                i += 1;
            }
        }
    }
    let s = String::from_utf8_lossy(&out).into_owned();
    // "/C:/clips": Windows' own.
    let b = s.as_bytes();
    if b.len() > 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' { s[1..].to_string() } else { s }
}

/// The last part of a path, of any system.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// What an empty name is called.
fn named<'a>(name: &'a str, or: &'a str) -> &'a str {
    if name.trim().is_empty() { or } else { name }
}

#[cfg(test)]
mod tests;
