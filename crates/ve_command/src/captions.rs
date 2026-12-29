//! Captions: laying a list of them on a track, reading a track back as a
//! list, and the edits only text has (splitting it, joining it). Moving and
//! trimming captions is [`crate::edit`]'s, as for any clip.

use std::sync::Arc;

use ve_model::*;
use ve_time::{Time, TimeRange};

use crate::edit::Builder;
use crate::{Command, CommandError};

/// One caption, apart from any track: what caption files hold.
#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub range: TimeRange,
    pub text: String,
    pub place: Option<CaptionPlace>,
}

/// How long a new caption is when nothing follows it closely.
pub const NEW_LENGTH: Time = Time::from_seconds(3);

pub fn clip_of(cue: &Cue) -> Clip {
    Clip {
        id: ClipId::new(),
        name: "Caption".into(),
        source: ClipSource::Caption { text: cue.text.clone(), place: cue.place },
        source_range: TimeRange::new(Time::ZERO, cue.range.duration),
        timeline_start: cue.range.start,
        enabled: true,
        link: None,
        effects: Default::default(),
        retime: Default::default(),
        transition_in: None,
        transition_out: None,
        channels: Vec::new(),
    }
}

/// The captions on `track` that show (disabled ones do not), in order.
pub fn cues(track: &Track) -> Vec<Cue> {
    track
        .clips
        .iter()
        .filter(|c| c.enabled)
        .filter_map(|c| match &c.source {
            ClipSource::Caption { text, place } => Some(Cue { range: c.timeline_range(), text: text.clone(), place: *place }),
            _ => None,
        })
        .collect()
}

/// `cues` as they are in a film that starts at `range`'s start and ends at
/// its end: those outside dropped, those crossing an end cut there.
pub fn within(cues: Vec<Cue>, range: TimeRange) -> Vec<Cue> {
    cues.into_iter().filter_map(|c| Some(Cue { range: c.range.intersection(range)?.shifted(-range.start), ..c })).collect()
}

/// Put `cues` in the order and shape a track holds: sorted, none empty, none
/// overlapping. Captions that start together become one (two people talking
/// at once); one that runs into the next ends where that begins. Also says
/// how many were changed.
pub fn tidy(mut cues: Vec<Cue>) -> (Vec<Cue>, usize) {
    cues.retain(|c| c.range.start >= Time::ZERO && !c.range.is_empty());
    cues.sort_by_key(|c| c.range.start);
    let mut out: Vec<Cue> = Vec::with_capacity(cues.len());
    let mut changed = 0;
    for c in cues {
        match out.last_mut() {
            Some(p) if p.range.start == c.range.start => {
                p.text = format!("{}\n{}", p.text, c.text);
                p.range.duration = p.range.duration.max(c.range.duration);
                p.place = p.place.or(c.place);
                changed += 1;
                continue;
            }
            Some(p) if p.range.end() > c.range.start => {
                p.range = TimeRange::from_bounds(p.range.start, c.range.start);
                changed += 1;
            }
            _ => {}
        }
        out.push(c);
    }
    (out, changed)
}

/// A new caption track in `seq` holding `cues` (which must be [`tidy`]).
/// Returns the track's id with the command.
pub fn add_track(p: &Project, seq: SequenceId, settings: CaptionSettings, cues: &[Cue]) -> Result<(TrackId, Command), CommandError> {
    let s = p.sequence(seq).ok_or(CommandError::NotFound("sequence"))?;
    // C1, C2 …: the first name not taken.
    let name = (1..).map(|n| format!("C{n}")).find(|n| !s.tracks.iter().any(|t| t.name == *n)).unwrap_or_default();
    let mut track = Track::new(TrackKind::Caption, name);
    track.captions = Some(Arc::new(settings));
    track.clips = cues.iter().map(|c| Arc::new(clip_of(c))).collect();
    let id = track.id;
    Ok((id, Command::AddTrack { sequence: seq, index: s.tracks.len(), track: Arc::new(track) }))
}

/// A new, empty caption on `track` at `at`: [`NEW_LENGTH`] long, or up to
/// the next caption. Returns its id with the command.
pub fn add(p: &Project, seq: SequenceId, track: TrackId, at: Time) -> Result<(ClipId, Command), CommandError> {
    let s = p.sequence(seq).ok_or(CommandError::NotFound("sequence"))?;
    let (_, t) = s.track(track).ok_or(CommandError::NotFound("track"))?;
    if t.clip_at(at).is_some() {
        return Err(CommandError::Overlap);
    }
    let next = t.clips.get(t.insertion_index(at)).map(|c| c.timeline_start);
    let end = next.map_or(at + NEW_LENGTH, |n| n.min(at + NEW_LENGTH));
    let clip = clip_of(&Cue { range: TimeRange::from_bounds(at, end), text: String::new(), place: None });
    let id = clip.id;
    let add = Command::AddClip { sequence: seq, track, clip: Arc::new(clip) };
    Ok((id, Command::Batch { label: "Add Caption".into(), commands: vec![add] }))
}

fn caption(p: &Project, clip: ClipId) -> Result<(&Arc<Sequence>, usize, &Arc<Clip>), CommandError> {
    p.find_clip(clip).filter(|(_, _, c)| c.caption().is_some()).ok_or(CommandError::NotFound("caption"))
}

fn changed(c: &Clip, label: &str, text: String, place: Option<CaptionPlace>) -> Command {
    let clip = Clip { source: ClipSource::Caption { text, place }, ..c.clone() };
    Command::Batch { label: label.into(), commands: vec![Command::SetClip { clip: Arc::new(clip) }] }
}

pub fn set_text(p: &Project, clip: ClipId, text: &str) -> Result<Command, CommandError> {
    let (_, _, c) = caption(p, clip)?;
    let ClipSource::Caption { place, .. } = c.source else { unreachable!() };
    Ok(changed(c, "Edit Caption", text.into(), place))
}

/// Where this one caption sits; `None`: where the track's style says.
pub fn set_place(p: &Project, clip: ClipId, place: Option<CaptionPlace>) -> Result<Command, CommandError> {
    let (_, _, c) = caption(p, clip)?;
    Ok(changed(c, "Move Caption", c.caption().unwrap_or_default().into(), place))
}

/// Cut a caption in two at `at`, sharing its words out by how much of its
/// time each part has. Returns the second part's id with the command.
pub fn split(p: &Project, clip: ClipId, at: Time) -> Result<(ClipId, Command), CommandError> {
    let (s, ti, c) = caption(p, clip)?;
    let r = c.timeline_range();
    if at <= r.start || at >= r.end() {
        return Err(CommandError::BadRange);
    }
    let ClipSource::Caption { text, place } = &c.source else { unreachable!() };
    let share = (at - r.start).as_seconds_f64() / r.duration.as_seconds_f64();
    let (a, b) = share_out(text, share);
    let mut left = (**c).clone();
    left.source_range.duration = at - r.start;
    left.source = ClipSource::Caption { text: a, place: *place };
    let mut right = clip_of(&Cue { range: TimeRange::from_bounds(at, r.end()), text: b, place: *place });
    right.enabled = c.enabled;
    let id = right.id;
    let commands = vec![Command::SetClip { clip: Arc::new(left) }, Command::AddClip { sequence: s.id, track: s.tracks[ti].id, clip: Arc::new(right) }];
    Ok((id, Command::Batch { label: "Split Caption".into(), commands }))
}

/// `text` in two at the word boundary nearest `share` of its length. A line
/// break counts as nearer than it is: that is where the text already parts.
fn share_out(text: &str, share: f64) -> (String, String) {
    let want = text.chars().count() as f64 * share;
    let best = text
        .char_indices()
        .enumerate()
        .filter(|(_, (_, ch))| ch.is_whitespace())
        .map(|(n, (byte, ch))| ((n as f64 - want).abs() * if ch == '\n' { 0.5 } else { 1.0 }, byte))
        .min_by(|a, b| a.0.total_cmp(&b.0));
    match best {
        Some((_, i)) => (text[..i].trim_end().into(), text[i..].trim_start().into()),
        // One word: it stays with the first part.
        None => (text.into(), String::new()),
    }
}

/// Join a caption with the one after it on its track: one caption over both
/// their times (and the gap between), their texts on lines of their own.
pub fn merge_with_next(p: &Project, clip: ClipId) -> Result<Command, CommandError> {
    let (s, ti, c) = caption(p, clip)?;
    let t = &s.tracks[ti];
    let next = t.clips.get(t.insertion_index(c.timeline_start)).ok_or(CommandError::NotFound("caption after this one"))?;
    let ClipSource::Caption { text, place } = &c.source else { unreachable!() };
    let texts: Vec<&str> = [text.as_str(), next.caption().unwrap_or_default()].into_iter().filter(|t| !t.trim().is_empty()).collect();
    let mut joined = (**c).clone();
    joined.source = ClipSource::Caption { text: texts.join("\n"), place: *place };
    joined.source_range.duration = next.timeline_range().end() - c.timeline_start;
    let mut b = Builder::new(p);
    b.push(Command::RemoveClip { clip: next.id })?;
    b.push(Command::SetClip { clip: Arc::new(joined) })?;
    b.finish("Merge Captions")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: i64) -> Time {
        Time::from_seconds(x)
    }

    fn cue(a: i64, b: i64, text: &str) -> Cue {
        Cue { range: TimeRange::from_bounds(s(a), s(b)), text: text.into(), place: None }
    }

    /// A project with `cues` on C1.
    fn project(list: &[Cue]) -> (Project, SequenceId, TrackId) {
        let mut p = Project::new("p");
        let seq = Sequence::new("s", SequenceFormat::default(), [Track::new(TrackKind::Video, "V1"), Track::new(TrackKind::Audio, "A1")]);
        let sid = seq.id;
        p.sequences.insert(sid, Arc::new(seq));
        let (t, c) = add_track(&p, sid, Default::default(), list).unwrap();
        (c.apply(&p).unwrap().project, sid, t)
    }

    fn on(p: &Project, sid: SequenceId, t: TrackId) -> Vec<Cue> {
        cues(p.sequence(sid).unwrap().track(t).unwrap().1)
    }

    /// Apply `c`, check that undoing it gives `p` back, and return the result.
    fn done(p: &Project, c: Command) -> Project {
        let a = c.apply(p).unwrap();
        assert_eq!(a.inverse.apply(&a.project).unwrap().project, *p, "undo");
        a.project
    }

    #[test]
    fn a_track_holds_what_it_was_given() {
        let list = [cue(1, 3, "One"), cue(3, 5, "Two\nlines")];
        let (p, sid, t) = project(&list);
        assert_eq!(on(&p, sid, t), list);
        assert_eq!(p.sequence(sid).unwrap().track(t).unwrap().1.name, "C1");
        let (_, c) = add_track(&p, sid, Default::default(), &[]).unwrap();
        assert_eq!(done(&p, c).sequence(sid).unwrap().tracks.last().unwrap().name, "C2");
    }

    #[test]
    fn overlaps_are_tidied() {
        let (out, changed) = tidy(vec![cue(4, 6, "c"), cue(1, 5, "a"), cue(8, 9, "x"), cue(8, 10, "y"), cue(11, 11, "empty")]);
        assert_eq!(out, [cue(1, 4, "a"), cue(4, 6, "c"), cue(8, 10, "x\ny")]);
        assert_eq!(changed, 2);
    }

    #[test]
    fn a_new_caption_stops_at_the_next() {
        let (p, sid, t) = project(&[cue(2, 4, "there")]);
        let (_, c) = add(&p, sid, t, s(1)).unwrap();
        assert_eq!(on(&done(&p, c), sid, t)[0], cue(1, 2, ""));
        let (_, c) = add(&p, sid, t, s(10)).unwrap();
        assert_eq!(on(&done(&p, c), sid, t)[1], cue(10, 13, ""));
        assert_eq!(add(&p, sid, t, s(3)).unwrap_err(), CommandError::Overlap);
    }

    #[test]
    fn splitting_shares_the_words() {
        let (p, sid, t) = project(&[cue(0, 4, "I never said\nthat to anyone")]);
        let id = p.sequence(sid).unwrap().track(t).unwrap().1.clips[0].id;
        let (_, c) = split(&p, id, s(2)).unwrap();
        assert_eq!(on(&done(&p, c), sid, t), [cue(0, 2, "I never said"), cue(2, 4, "that to anyone")]);
        assert!(split(&p, id, s(4)).is_err());
        assert_eq!(share_out("Héllo", 0.5), ("Héllo".into(), String::new()));
    }

    #[test]
    fn merging_covers_the_gap() {
        let (p, sid, t) = project(&[cue(0, 1, "One"), cue(3, 4, "two"), cue(4, 5, "three")]);
        let id = |i: usize| p.sequence(sid).unwrap().track(t).unwrap().1.clips[i].id;
        let q = done(&p, merge_with_next(&p, id(0)).unwrap());
        assert_eq!(on(&q, sid, t), [cue(0, 4, "One\ntwo"), cue(4, 5, "three")]);
        assert!(merge_with_next(&p, id(2)).is_err(), "nothing after the last");
    }

    #[test]
    fn a_part_of_the_film_has_its_own_times() {
        let part = within(vec![cue(0, 1, "before"), cue(4, 7, "across"), cue(8, 9, "in"), cue(20, 21, "after")], TimeRange::from_bounds(s(5), s(10)));
        assert_eq!(part, [cue(0, 2, "across"), cue(3, 4, "in")]);
    }

    #[test]
    fn captions_and_clips_keep_to_their_tracks() {
        let (p, sid, t) = project(&[cue(0, 1, "One")]);
        let seq = p.sequence(sid).unwrap();
        let (v1, id) = (seq.tracks[0].id, seq.track(t).unwrap().1.clips[0].id);
        assert_eq!(Command::MoveClip { clip: id, track: v1, start: s(5) }.apply(&p).unwrap_err(), CommandError::WrongTrackKind(TrackKind::Video));
        // Captions alone make a length; beside video they do not add to it.
        assert_eq!(seq.duration(), s(1));
        let matte = Clip { source: ClipSource::Generator { plugin: PluginRef { api: PluginApi::Builtin, id: "ve.color".into(), major_version: 1 } }, ..clip_of(&cue(0, 1, "")) };
        let q = Command::Batch { label: String::new(), commands: vec![
            Command::AddClip { sequence: sid, track: v1, clip: Arc::new(Clip { id: ClipId::new(), ..matte.clone() }) },
            Command::MoveClip { clip: id, track: t, start: s(7) },
        ] }.apply(&p).unwrap().project;
        assert_eq!((q.sequence(sid).unwrap().duration(), q.sequence(sid).unwrap().extent()), (s(1), s(8)));
        assert_eq!(Command::AddClip { sequence: sid, track: t, clip: Arc::new(matte) }.apply(&q).unwrap_err(), CommandError::WrongTrackKind(TrackKind::Caption));
    }
}
