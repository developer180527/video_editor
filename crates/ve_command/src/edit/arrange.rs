//! Arranging many clips at once: moving, duplicating, copying and pasting
//! them, and closing gaps. What is put down replaces what it lands on, as an
//! overwrite edit does.

use super::*;
use ve_time::{Rate, TimeRange};

/// The tracks of `kind`, V1 (A1, C1) first.
fn lanes(s: &Sequence, kind: TrackKind) -> Vec<TrackId> {
    s.tracks.iter().filter(|t| t.kind == kind).map(|t| t.id).collect()
}

/// Put `items` down, over whatever is there.
fn put(b: &mut Builder, seq: SequenceId, items: Vec<(TrackId, Clip)>) -> Result<(), CommandError> {
    // The parts of linked clips cut by the same edge stay linked.
    let mut links = HashMap::new();
    for (t, c) in &items {
        clear_with(b, seq, &[*t], c.timeline_range(), &mut links)?;
    }
    for (t, c) in items {
        b.push(Command::AddClip { sequence: seq, track: t, clip: Arc::new(c) })?;
    }
    Ok(())
}

/// Give `c` an id of its own, and its link group one shared by its copies.
fn anew(c: &mut Clip, links: &mut HashMap<LinkId, LinkId>) {
    c.id = ClipId::new();
    c.link = c.link.map(|l| *links.entry(l).or_insert_with(LinkId::new));
}

/// Move `clips` (of one sequence) by `by`, those on `kind` tracks also up
/// `lanes_by` tracks (V1 to V2, A1 to A2) — as far as there are tracks. With
/// `copy` they stay, and copies go. Returns the clips that moved, or the
/// copies.
pub fn move_clips(p: &Project, clips: &[ClipId], by: Time, kind: TrackKind, lanes_by: isize, copy: bool) -> Result<(Command, Vec<ClipId>), CommandError> {
    let first = *clips.first().ok_or(CommandError::NotFound("clip"))?;
    let (seq, _, _) = find(p, first)?;
    let s = p.sequence(seq).ok_or(CommandError::NotFound("sequence"))?;
    let of_kind = lanes(s, kind);
    let mut found = Vec::new();
    for &id in clips {
        let (cs, t, c) = find(p, id)?;
        if cs != seq {
            return Err(CommandError::NotFound("clip in this sequence"));
        }
        found.push((t, of_kind.iter().position(|x| *x == t), c));
    }
    // All of them by the same, so they keep their places among each other.
    let at = found.iter().filter_map(|(_, l, _)| *l);
    let (low, high) = (at.clone().min().unwrap_or(0) as isize, at.max().unwrap_or(0) as isize);
    let up = lanes_by.clamp(-low, (of_kind.len() as isize - 1 - high).max(-low));
    let mut b = Builder::new(p);
    let mut links = HashMap::new();
    let mut items = Vec::new();
    for (t, lane, c) in found {
        let mut new = (*c).clone();
        new.timeline_start += by;
        if new.timeline_start < Time::ZERO {
            return Err(CommandError::BadRange);
        }
        if copy {
            anew(&mut new, &mut links);
        } else {
            b.push(Command::RemoveClip { clip: c.id })?;
        }
        items.push((lane.map_or(t, |l| of_kind[(l as isize + up) as usize]), new));
    }
    let ids = items.iter().map(|(_, c)| c.id).collect();
    put(&mut b, seq, items)?;
    Ok((b.finish(if copy { "Duplicate" } else { "Move" })?, ids))
}

/// A clip as copied: which track of its kind it was on, and how long after
/// the first of those copied with it it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct Copied {
    pub kind: TrackKind,
    pub lane: usize,
    pub after: Time,
    pub clip: Arc<Clip>,
}

/// `clips`, to be pasted later, wherever the originals are by then.
pub fn copied(p: &Project, clips: &[ClipId]) -> Vec<Copied> {
    let mut out: Vec<Copied> = clips
        .iter()
        .filter_map(|id| {
            let (s, ti, c) = p.find_clip(*id)?;
            let t = &s.tracks[ti];
            Some(Copied { kind: t.kind, lane: lanes(s, t.kind).iter().position(|x| *x == t.id)?, after: c.timeline_start, clip: c.clone() })
        })
        .collect();
    let first = out.iter().map(|c| c.after).min().unwrap_or(Time::ZERO);
    out.iter_mut().for_each(|c| c.after -= first);
    out
}

/// Put `items` into `seq` from `at` on: the lowest of each kind on the first
/// of `targets` of that kind (else the track it came from), the rest above
/// it as they were. Tracks they need are added. Returns the new clips.
pub fn paste(p: &Project, seq: SequenceId, at: Time, items: &[Copied], targets: &[TrackId]) -> Result<(Command, Vec<ClipId>), CommandError> {
    let mut b = Builder::new(p);
    let (mut links, mut placed) = (HashMap::new(), Vec::new());
    for kind in [TrackKind::Video, TrackKind::Audio, TrackKind::Caption] {
        let of_kind: Vec<&Copied> = items.iter().filter(|i| i.kind == kind).collect();
        let Some(low) = of_kind.iter().map(|i| i.lane).min() else { continue };
        let high = of_kind.iter().map(|i| i.lane).max().unwrap_or(low);
        let mut to = lanes(p.sequence(seq).ok_or(CommandError::NotFound("sequence"))?, kind);
        let base = to.iter().position(|t| targets.contains(t)).unwrap_or(low);
        while to.len() <= base + high - low {
            let s = b.project().sequence(seq).ok_or(CommandError::NotFound("sequence"))?;
            // (After the last of its kind; video comes before sound.)
            let index = s.tracks.iter().rposition(|t| t.kind == kind).map_or(if kind == TrackKind::Video { 0 } else { s.tracks.len() }, |i| i + 1);
            let letter = match kind {
                TrackKind::Video => "V",
                TrackKind::Audio => "A",
                TrackKind::Caption => "C",
            };
            let t = Track::new(kind, format!("{letter}{}", to.len() + 1));
            to.push(t.id);
            b.push(Command::AddTrack { sequence: seq, index, track: Arc::new(t) })?;
        }
        for i in of_kind {
            let mut c = (*i.clip).clone();
            c.timeline_start = at + i.after;
            anew(&mut c, &mut links);
            placed.push((to[base + i.lane - low], c));
        }
    }
    let ids = placed.iter().map(|(_, c)| c.id).collect();
    put(&mut b, seq, placed)?;
    Ok((b.finish("Paste")?, ids))
}

/// Give each of `to` the effects of `from` — Motion, Opacity, Volume and the
/// rest, masks and keyframes with them — in place of its own. Sound's go to
/// sound and picture's to picture; captions have none.
pub fn paste_attributes(p: &Project, from: &Copied, to: &[ClipId]) -> Result<Command, CommandError> {
    let own = |c: &Clip, e: &Effect| matches!(&c.source, ClipSource::Generator { plugin } if *plugin == e.plugin);
    let mut b = Builder::new(p);
    for &id in to {
        let (s, ti, c) = p.find_clip(id).ok_or(CommandError::NotFound("clip"))?;
        if s.tracks[ti].kind != from.kind || from.kind == TrackKind::Caption {
            continue;
        }
        let same = c.source == from.clip.source;
        let mut new = (**c).clone();
        // What a title says and looks like is its own.
        new.effects = c.effects.iter().filter(|e| own(c, e)).cloned().collect();
        for e in from.clip.effects.iter().filter(|e| !own(&from.clip, e)) {
            let mut e = (**e).clone();
            e.id = EffectId::new();
            if !same {
                // Of other footage: how its camera moved, and where its
                // middle is.
                e.params.remove("path");
                let was = c.effects.iter().find(|x| x.plugin == e.plugin).and_then(|x| x.params.get("anchor"));
                if let Some(a) = was {
                    e.params.insert("anchor".into(), a.clone());
                }
            }
            new.effects.push_back(Arc::new(e));
        }
        b.push(Command::SetClip { clip: Arc::new(new) })?;
    }
    b.finish("Paste Attributes")
}

/// The empty stretch of `track` around `at`, when a clip follows it.
pub fn gap_at(track: &Track, at: Time) -> Option<TimeRange> {
    if track.clip_at(at).is_some() {
        return None;
    }
    let i = track.insertion_index(at);
    let start = i.checked_sub(1).map_or(Time::ZERO, |j| track.clips[j].timeline_range().end());
    let next = track.clips.get(i)?;
    (next.timeline_start > start).then(|| TimeRange::from_bounds(start, next.timeline_start))
}

/// Close the gap at `at` on `track`. Everything after it moves up, on every
/// unlocked track, so that nothing slips out of sync; where another track
/// has no room for that, only this track and what is linked to it does.
pub fn close_gap(p: &Project, seq: SequenceId, tr: TrackId, at: Time) -> Result<Command, CommandError> {
    let s = p.sequence(seq).ok_or(CommandError::NotFound("sequence"))?;
    let gap = gap_at(track(p, seq, tr)?, at).ok_or(CommandError::NotFound("gap there"))?;
    let back = Time::ZERO - gap.duration;
    let mut b = Builder::new(p);
    let all = s.tracks.iter().filter(|t| !t.locked).try_for_each(|t| shift_track(&mut b, seq, t.id, gap.end(), back, &[]));
    if all.is_ok() {
        return b.finish("Close Gap");
    }
    let after: Vec<ClipId> = track(p, seq, tr)?.clips.iter().filter(|c| c.timeline_start >= gap.end()).map(|c| c.id).collect();
    let mut after: Vec<Arc<Clip>> = with_linked(p, &after, true).into_iter().filter_map(|c| p.find_clip(c).map(|(_, _, c)| c.clone())).collect();
    after.sort_by_key(|c| c.timeline_start);
    let mut b = Builder::new(p);
    for c in after {
        let (_, t, _) = find(p, c.id)?;
        b.push(Command::MoveClip { clip: c.id, track: t, start: c.timeline_start + back })?;
    }
    b.finish("Close Gap")
}

/// `edit` by `by`, or by as much of it, in whole frames, as can be: a trim
/// stops at the next clip, or where its media ends. With how much that was.
/// `Err`: not even a frame of it can be.
pub fn as_far_as(by: Time, rate: Rate, edit: impl Fn(Time) -> Result<Command, CommandError>) -> Result<(Command, Time), CommandError> {
    let why = match edit(by) {
        Ok(c) => return Ok((c, by)),
        Err(e) => e,
    };
    let sign = if by < Time::ZERO { -1 } else { 1 };
    let frames = |n: i64| rate.frame_to_time(n * sign);
    // Whatever fails, fails by more of it too.
    let (mut good, mut bad) = (0, (by.ticks().abs() / rate.frame_duration().ticks().max(1)) + 1);
    let mut best = None;
    while bad - good > 1 {
        let n = (good + bad) / 2;
        match edit(frames(n)) {
            Ok(c) => (good, best) = (n, Some((c, frames(n)))),
            Err(_) => bad = n,
        }
    }
    best.ok_or(why)
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;

    /// Two linked pairs, 0–4 and 4–10 s, and V2 with 2–3 s.
    fn film() -> (F, [ClipId; 5], TrackId) {
        let mut f = fixture();
        let (l1, l2) = (LinkId::new(), LinkId::new());
        let v2 = Track::new(TrackKind::Video, "V2");
        let v2id = v2.id;
        let clips = [linked_clip(&f, 0, 0, 4, Some(l1)), linked_clip(&f, 0, 0, 4, Some(l1)), linked_clip(&f, 4, 10, 6, Some(l2)), linked_clip(&f, 4, 10, 6, Some(l2)), clip(&f, 2, 50, 1)];
        let mut p = Command::AddTrack { sequence: f.seq, index: 1, track: Arc::new(v2) }.apply(&f.p).unwrap().project;
        for (t, c) in [f.v1, f.a1, f.v1, f.a1, v2id].into_iter().zip(&clips) {
            p = Command::AddClip { sequence: f.seq, track: t, clip: c.clone() }.apply(&p).unwrap().project;
        }
        f.p = p;
        (f, clips.map(|c| c.id), v2id)
    }

    /// (start, length, media start) of each clip on `t`, in seconds.
    fn on(p: &Project, seq: SequenceId, t: TrackId) -> Vec<(f64, f64, f64)> {
        let f = |t: Time| t.as_seconds_f64();
        p.sequences[&seq].track(t).unwrap().1.clips.iter().map(|c| (f(c.timeline_start), f(c.source_range.duration), f(c.source_range.start))).collect()
    }

    #[test]
    fn many_move_together_and_over_what_is_there() {
        let (f, [v, a, _, _, top], v2) = film();
        // The first pair and V2's clip, 5 s later, up one: V2's cannot, so
        // none do.
        let (cmd, ids) = move_clips(&f.p, &[v, a, top], s(5), TrackKind::Video, 1, false).unwrap();
        let done = cmd.apply(&f.p).unwrap();
        assert_eq!(ids, [v, a, top]);
        let two = [(4.0, 1.0, 10.0), (5.0, 4.0, 0.0), (9.0, 1.0, 15.0)];
        assert_eq!((on(&done.project, f.seq, f.v1), on(&done.project, f.seq, f.a1)), (two.to_vec(), two.to_vec()));
        assert_eq!(on(&done.project, f.seq, v2), [(7.0, 1.0, 50.0)]);
        // The ends left of the pair it landed on are pairs still.
        let tail = done.project.sequences[&f.seq].track(f.v1).unwrap().1.clips[2].id;
        assert_eq!(linked(&done.project, tail).len(), 2);
        assert_eq!(done.inverse.apply(&done.project).unwrap().project, f.p);
        // Alone, the pair's picture goes up, its sound along.
        let p = move_clips(&f.p, &[v, a], s(20), TrackKind::Video, 1, false).unwrap().0.apply(&f.p).unwrap().project;
        assert_eq!((on(&p, f.seq, v2).last(), on(&p, f.seq, f.a1).last()), (Some(&(20.0, 4.0, 0.0)), Some(&(20.0, 4.0, 0.0))));
        assert!(move_clips(&f.p, &[v, a], s(-1), TrackKind::Video, 0, false).is_err(), "not before the start");
    }

    #[test]
    fn copies_are_clips_of_their_own() {
        let (f, [v, a, ..], _) = film();
        let (cmd, ids) = move_clips(&f.p, &[v, a], s(12), TrackKind::Video, 0, true).unwrap();
        let p = cmd.apply(&f.p).unwrap().project;
        assert_eq!(on(&p, f.seq, f.v1), [(0.0, 4.0, 0.0), (4.0, 6.0, 10.0), (12.0, 4.0, 0.0)]);
        let mut pair = linked(&p, ids[0]);
        pair.sort();
        let mut want = ids.clone();
        want.sort();
        assert_eq!(pair, want, "linked to each other, not to what they are copies of");
        assert_eq!(linked(&p, v).len(), 2);
    }

    #[test]
    fn pasting_goes_to_the_targeted_tracks_and_adds_what_is_missing() {
        let (f, [v, a, _, _, top], v2) = film();
        let held = copied(&f.p, &[top, v, a]);
        assert_eq!(held.iter().map(|c| (c.lane, c.after)).collect::<Vec<_>>(), [(1, s(2)), (0, s(0)), (0, s(0))]);
        // Onto V2: V2's own then needs a V3.
        let (cmd, ids) = paste(&f.p, f.seq, s(30), &held, &[v2, f.a1]).unwrap();
        let p = cmd.apply(&f.p).unwrap().project;
        let q = &p.sequences[&f.seq];
        assert_eq!(q.tracks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["V1", "V2", "V3", "A1"]);
        assert_eq!(on(&p, f.seq, q.tracks[2].id), [(32.0, 1.0, 50.0)]);
        assert_eq!((on(&p, f.seq, v2).last(), on(&p, f.seq, f.a1).last()), (Some(&(30.0, 4.0, 0.0)), Some(&(30.0, 4.0, 0.0))));
        assert_eq!(ids.len(), 3);
        // The originals gone meanwhile, it is the same.
        let without = lift(&f.p, &[v, top], true).unwrap().apply(&f.p).unwrap().project;
        assert_eq!(on(&paste(&without, f.seq, s(0), &held, &[]).unwrap().0.apply(&without).unwrap().project, f.seq, f.v1)[0], (0.0, 4.0, 0.0));
    }

    #[test]
    fn attributes_go_to_their_own_kind() {
        let (mut f, [v, a, v_2, a_2, _], _) = film();
        let fx = |id: &str, k: &str, x: f64| {
            let params = [(k.to_string(), Param::Constant(Value::Float(x)))].into_iter().collect();
            Arc::new(Effect { id: EffectId::new(), plugin: PluginRef { api: PluginApi::Builtin, id: id.into(), major_version: 1 }, enabled: true, params, masks: Default::default() })
        };
        for (c, e) in [(v, fx("ve.motion", "scale", 50.0)), (v, fx("blur", "size", 3.0)), (v_2, fx("ve.motion", "scale", 80.0)), (a_2, fx("ve.volume", "level", -6.0))] {
            f.p = Command::AddEffect { clip: c, index: 0, effect: e }.apply(&f.p).unwrap().project;
        }
        let from = copied(&f.p, &[v]).remove(0);
        let p = paste_attributes(&f.p, &from, &[v_2, a_2]).unwrap().apply(&f.p).unwrap().project;
        let of = |c| p.find_clip(c).unwrap().2.effects.iter().map(|e| (e.plugin.id.clone(), e.params.values().next().unwrap().clone())).collect::<Vec<_>>();
        assert_eq!(of(v_2), of(v));
        assert_eq!(of(a_2)[0].0, "ve.volume");
        assert!(paste_attributes(&f.p, &from, &[a]).is_err(), "nothing it suits");
    }

    #[test]
    fn gaps_close_in_sync() {
        let (f, [v, a, v_2, _, _], _) = film();
        // The first pair gone: 0–4 is a gap, with V2's clip over it.
        let p = lift(&f.p, &[v], true).unwrap().apply(&f.p).unwrap().project;
        let t = |p: &Project, id| p.sequences[&f.seq].track(id).unwrap().1.clone();
        assert_eq!(gap_at(&t(&p, f.v1), s(1)), Some(TimeRange::new(s(0), s(4))));
        assert_eq!(gap_at(&t(&p, f.v1), s(12)), None, "nothing after it");
        let q = close_gap(&p, f.seq, f.v1, s(1)).unwrap().apply(&p).unwrap().project;
        assert_eq!((on(&q, f.seq, f.v1)[0].0, on(&q, f.seq, f.a1)[0].0), (0.0, 0.0));
        // Sound of its own running up to a later clip: no room there; the
        // picture and its linked sound move, the rest stays.
        let mut p = lift(&f.p, &[v], false).unwrap().apply(&f.p).unwrap().project;
        let a2 = Track::new(TrackKind::Audio, "A2");
        let id = a2.id;
        p = Command::AddTrack { sequence: f.seq, index: 3, track: Arc::new(a2) }.apply(&p).unwrap().project;
        for c in [clip(&f, 0, 0, 5), clip(&f, 5, 0, 5)] {
            p = Command::AddClip { sequence: f.seq, track: id, clip: c }.apply(&p).unwrap().project;
        }
        assert!(close_gap(&p, f.seq, f.v1, s(1)).is_err(), "its own sound is in the way");
        let p = lift(&p, &[a], false).unwrap().apply(&p).unwrap().project;
        let q = close_gap(&p, f.seq, f.v1, s(1)).unwrap().apply(&p).unwrap().project;
        assert_eq!((on(&q, f.seq, f.v1)[0].0, on(&q, f.seq, f.a1)[0].0, on(&q, f.seq, id)[1].0), (0.0, 0.0, 5.0));
        assert_eq!(q.find_clip(v_2).unwrap().2.timeline_start, s(0));
    }

    #[test]
    fn edits_go_as_far_as_they_can() {
        let (f, [v, _, v_2, ..], _) = film();
        let r = Rate::FPS_25;
        let trim = |c, edge| {
            let p = &f.p;
            move |by| {
                let mut b = Builder::new(p);
                b.push(Command::TrimClip { clip: c, edge, delta: by })?;
                b.finish("Trim")
            }
        };
        // Its media lasts to 100: from 16, 84 more.
        assert_eq!(as_far_as(s(200), r, trim(v_2, Edge::End)).unwrap().1, s(84));
        assert_eq!(as_far_as(s(3), r, trim(v_2, Edge::End)).unwrap().1, s(3));
        // Shorter, down to a frame.
        assert_eq!(as_far_as(s(-9), r, trim(v_2, Edge::End)).unwrap().1, r.frame_to_time(1) - s(6));
        // Right against the next clip: not at all.
        assert!(matches!(as_far_as(s(1), r, trim(v, Edge::End)), Err(CommandError::Overlap)));
    }
}
