//! Lift, Extract and Match Frame: taking a range out of the sequence, and
//! finding a sequence frame's source (and back).

use libgui::*;
use ve_engine::{edit, Command, Edge, MarksOwner};
use ve_model::*;
use ve_time::{Time, TimeRange};

use crate::menu::Action;
use crate::EditorUi;

/// The frame of `clip` (its own time from its start) that shows source
/// time `media`, if it shows it at all. Exact for normal speed; otherwise
/// the first frame that lands on it (speed changes and remaps included).
pub(crate) fn clip_time_of(clip: &Clip, media: Time, rate: ve_time::Rate) -> Option<Time> {
    if !clip.media_extent().contains(media) {
        return None;
    }
    if clip.retime.is_normal() {
        return Some(media - clip.source_range.start);
    }
    let target = media.to_frame(rate);
    let frames = clip.source_range.duration.to_frame(rate).max(1);
    (0..frames).map(|k| rate.frame_to_time(k)).find(|t| clip.media_time(*t).to_frame(rate) == target)
}

impl EditorUi {
    /// The sequence's in to out (its start or end where one is unset);
    /// `None` when neither is set: lifting everything is never what a
    /// stray key press meant.
    fn marked_range(&mut self) -> Option<(Sequence, TimeRange)> {
        let seq = self.active_seq()?;
        let (i, o) = (seq.marks.in_point, seq.marks.out_point);
        if i.is_none() && o.is_none() {
            self.errors.push("Mark an In and Out on the sequence first (I and O).".into());
            return None;
        }
        let (start, end) = (i.unwrap_or(Time::ZERO), o.unwrap_or(seq.duration()));
        if end <= start {
            self.errors.push("The sequence's Out is not after its In.".into());
            return None;
        }
        Some(((*seq).clone(), TimeRange::new(start, end - start)))
    }

    /// Lift (;): take the sequence's in-to-out out of the targeted tracks,
    /// leaving a gap. The marks stay, ready for the next edit.
    pub(crate) fn lift(&mut self) {
        let Some((seq, range)) = self.marked_range() else {
            return;
        };
        let tracks: Vec<TrackId> = seq.tracks.iter().filter(|t| self.view.targeted.contains(&t.id) && !t.locked).map(|t| t.id).collect();
        if tracks.is_empty() {
            self.errors.push("Target the tracks to lift from.".into());
            return;
        }
        let r = edit::lift_range(self.snap(), seq.id, &tracks, range);
        self.run_edit(r);
    }

    /// Extract ('): take the sequence's in-to-out out of every unlocked
    /// track and close the gap, so nothing slips out of sync. The playhead
    /// parks at the join; the marks go (the range no longer exists).
    pub(crate) fn extract(&mut self) {
        let Some((seq, range)) = self.marked_range() else {
            return;
        };
        let tracks: Vec<TrackId> = seq.tracks.iter().filter(|t| !t.locked).map(|t| t.id).collect();
        let r = edit::extract_range(self.snap(), seq.id, &tracks, range).map(|cmd| {
            let marks = Marks { in_point: None, out_point: None, ..seq.marks.clone() };
            // One undo step: the edit and the cleared marks.
            Command::Batch { label: "Extract".into(), commands: vec![cmd, Command::SetMarks { owner: MarksOwner::Sequence(seq.id), marks }] }
        });
        if r.is_ok() {
            self.seek(range.start);
        }
        self.run_edit(r);
    }

    /// The clip Match Frame matches: on the targeted video tracks from the
    /// top, then any video track, then the audio.
    fn clip_for_match(&self) -> Option<Clip> {
        let seq = self.active_seq()?;
        let t = self.playhead;
        let video = seq.tracks.iter().rev().filter(|tr| tr.kind == TrackKind::Video && tr.enabled);
        let targeted = video.clone().filter(|tr| self.view.targeted.contains(&tr.id));
        let audio = seq.tracks.iter().filter(|tr| tr.kind == TrackKind::Audio);
        targeted.chain(video).chain(audio).find_map(|tr| tr.clip_at(t).filter(|c| c.enabled).map(|c| (**c).clone()))
    }

    /// Match Frame (F): open the clip under the playhead in the Source
    /// monitor at the very frame showing, marked to the part the clip uses.
    /// A nested sequence opens instead, at that frame.
    pub(crate) fn match_frame(&mut self) {
        let Some(clip) = self.clip_for_match() else {
            self.errors.push("No clip under the playhead to match.".into());
            return;
        };
        let media = clip.source_time(self.playhead);
        match clip.source {
            ClipSource::Asset { asset, .. } => {
                let extent = clip.media_extent();
                let marks = self.snap().assets.get(&asset).map(|a| a.marks.clone()).unwrap_or_default();
                let marks = Marks { in_point: Some(extent.start), out_point: Some(extent.end()), ..marks };
                self.run(Command::SetMarks { owner: MarksOwner::Asset(asset), marks });
                self.open_in_source(asset);
                // The Source monitor opens at the in point; then this frame.
                self.source_seek_on_open = Some((asset, media));
            }
            ClipSource::Sequence { sequence, .. } => {
                self.open_sequence(sequence);
                self.seek(media);
            }
            ClipSource::Generator { .. } | ClipSource::Caption { .. } => self.errors.push("A generated clip has no source to match.".into()),
        }
    }

    /// Reverse Match Frame (Shift+R): put the program playhead on the
    /// sequence frame that shows the Source monitor's frame.
    pub(crate) fn reverse_match_frame(&mut self) {
        let Some(source) = self.engine.source() else {
            self.errors.push("Open a clip in the Source monitor first.".into());
            return;
        };
        let Some(seq) = self.active_seq() else { return };
        let media = self.source_playhead;
        let rate = seq.format.rate;
        // The first use in the sequence, from the top track down.
        let found = seq.tracks.iter().rev().flat_map(|t| t.clips.iter()).find_map(|c| match c.source {
            ClipSource::Asset { asset, .. } if asset == source.asset => clip_time_of(c, media, rate).map(|t| c.timeline_start + t),
            _ => None,
        });
        match found {
            Some(t) => {
                self.engine.stop();
                self.seek(t);
            }
            None => self.errors.push("That frame is not used in the sequence.".into()),
        }
    }
}

impl EditorUi {
    /// The selected clips, those they are linked to among them (if they are
    /// to follow), that are in the sequence shown.
    fn chosen(&self) -> Vec<ClipId> {
        let Some(seq) = self.active_seq() else { return Vec::new() };
        let mut all = self.view.selection.clone();
        if self.view.linked {
            all.extend(self.view.selection.iter().flat_map(|c| edit::linked(self.snap(), *c)));
        }
        let mut seen = std::collections::HashSet::new();
        all.retain(|c| seq.tracks.iter().any(|t| t.clips.iter().any(|x| x.id == *c)) && seen.insert(*c));
        all
    }

    pub(crate) fn copy_clips(&mut self) {
        let chosen = self.chosen();
        if !chosen.is_empty() {
            self.view.copied = edit::copied(self.snap(), &chosen);
        }
    }

    pub(crate) fn cut_clips(&mut self) {
        let chosen = self.chosen();
        if chosen.is_empty() {
            return;
        }
        self.copy_clips();
        self.view.selection.clear();
        let r = edit::lift(self.snap(), &chosen, false).map(|c| Command::Batch { label: "Cut".into(), commands: vec![c] });
        self.run_edit(r);
    }

    /// What was copied, at the playhead; which goes to its end, for the next.
    pub(crate) fn paste_clips(&mut self) {
        let Some(seq) = self.active_seq() else { return };
        if self.view.copied.is_empty() {
            return;
        }
        let snap = self.snap();
        let gone = self.view.copied.iter().any(|c| match &c.clip.source {
            ClipSource::Asset { asset, .. } => !snap.assets.contains_key(asset),
            ClipSource::Sequence { sequence, .. } => !snap.sequences.contains_key(sequence),
            _ => false,
        });
        if gone {
            self.errors.push("What was copied is not of this project.".into());
            return;
        }
        let targets: Vec<TrackId> = seq.tracks.iter().filter(|t| self.view.targeted.contains(&t.id)).map(|t| t.id).collect();
        // (Checked here, or the clips would seem selected that never came.)
        let made = edit::paste(snap, seq.id, self.playhead, &self.view.copied, &targets).and_then(|(c, ids)| c.apply(snap).map(|_| (c, ids)));
        match made {
            Ok((cmd, ids)) => {
                let end = self.view.copied.iter().map(|c| c.after + c.clip.source_range.duration).max().unwrap_or(Time::ZERO);
                self.view.selection = ids;
                self.view.selected_gap = None;
                self.run(cmd);
                self.seek_after_edit = Some((self.playhead + end, std::time::Instant::now()));
            }
            Err(e) => self.errors.push(e.to_string()),
        }
    }

    /// The effects of what was copied, onto the selected clips: a picture's
    /// to pictures, and sound's to sound.
    pub(crate) fn paste_attributes(&mut self) {
        let chosen = self.chosen();
        let of = |k: TrackKind| self.view.copied.iter().find(|c| c.kind == k);
        let made: Vec<Command> = [TrackKind::Video, TrackKind::Audio].into_iter().filter_map(of).filter_map(|from| edit::paste_attributes(self.snap(), from, &chosen).ok()).collect();
        if made.is_empty() {
            self.errors.push("Copy a clip, then select others of its kind to give its effects to.".into());
            return;
        }
        self.run(Command::Batch { label: "Paste Attributes".into(), commands: made });
    }

    /// Every clip on the tracks that are not locked.
    pub(crate) fn select_all(&mut self) {
        let Some(seq) = self.active_seq() else { return };
        self.view.selection = seq.tracks.iter().filter(|t| !t.locked).flat_map(|t| t.clips.iter().map(|c| c.id)).collect();
    }

    /// Move the selected clips by `frames`.
    pub(crate) fn nudge_clips(&mut self, frames: i64) {
        let (Some(seq), chosen) = (self.active_seq(), self.chosen()) else { return };
        if chosen.is_empty() {
            return;
        }
        let rate = seq.format.rate;
        let by = if frames < 0 { Time::ZERO - rate.frame_to_time(-frames) } else { rate.frame_to_time(frames) };
        let r = edit::move_clips(self.snap(), &chosen, by, TrackKind::Video, 0, false).map(|m| m.0);
        // (Against the start there is nowhere to go: not worth a word.)
        if !matches!(r, Err(ve_engine::CommandError::BadRange)) {
            self.run_edit(r);
        }
    }

    /// Close the gap that was clicked, or the one at the playhead on a
    /// targeted track.
    pub(crate) fn close_gap(&mut self) {
        let Some(seq) = self.active_seq() else { return };
        let here = || seq.tracks.iter().filter(|t| self.view.targeted.contains(&t.id)).find(|t| edit::gap_at(t, self.playhead).is_some()).map(|t| (t.id, self.playhead));
        let Some((track, at)) = self.view.selected_gap.or_else(here) else {
            self.errors.push("Click a gap between clips first.".into());
            return;
        };
        self.view.selected_gap = None;
        match edit::close_gap(self.snap(), seq.id, track, at) {
            Err(ve_engine::CommandError::Overlap) => self.errors.push("A clip on another track is in the way.".into()),
            r => self.run_edit(r),
        }
    }

    /// Q and W: trim the clip under the playhead, its start (or its end)
    /// coming to the playhead, and close up what that leaves.
    pub(crate) fn trim_to_playhead(&mut self, edge: Edge) {
        let (Some(seq), Some(clip)) = (self.active_seq(), self.clip_under_playhead()) else { return };
        let (r, at) = (clip.timeline_range(), self.playhead.round_to_frame(seq.format.rate));
        let by = if edge == Edge::Start { at - r.start } else { at - r.end() };
        if by == Time::ZERO || at <= r.start && edge == Edge::End {
            return;
        }
        let made = edit::ripple_trim(self.snap(), clip.id, edge, by, self.view.linked);
        if made.is_ok() && edge == Edge::Start {
            self.seek(r.start);
        }
        self.run_edit(made);
    }
}

/// Lift, Extract and Match Frame shortcuts, and those for arranging clips.
pub(crate) fn shortcuts(app: &mut EditorUi, ui: &mut Ui) {
    let key = |ui: &mut Ui, k: Key| ui.consume_shortcut(Shortcut::plain(k));
    if key(ui, Key::Semicolon) {
        app.lift();
    }
    if key(ui, Key::Quote) {
        app.extract();
    }
    if key(ui, Key::F) {
        app.match_frame();
    }
    if ui.consume_shortcut(Shortcut::plain(Key::R).shift()) {
        app.reverse_match_frame();
    }
    for (k, act) in [(Key::C, Action::Copy), (Key::X, Action::Cut), (Key::V, Action::Paste), (Key::A, Action::SelectAll)] {
        if ui.consume_shortcut(Shortcut::plain(k).logo()) || ui.consume_shortcut(Shortcut::plain(k).ctrl()) {
            app.perform(&act);
        }
    }
    if ui.consume_shortcut(Shortcut::plain(Key::V).logo().alt()) || ui.consume_shortcut(Shortcut::plain(Key::V).ctrl().alt()) {
        app.paste_attributes();
    }
    if ui.consume_shortcut(Shortcut::plain(Key::A).logo().shift()) || ui.consume_shortcut(Shortcut::plain(Key::A).ctrl().shift()) {
        app.view.selection.clear();
    }
    if key(ui, Key::Q) {
        app.trim_to_playhead(Edge::Start);
    }
    if key(ui, Key::W) {
        app.trim_to_playhead(Edge::End);
    }
    if key(ui, Key::Backslash) {
        app.zoom_to_fit();
    }
}
