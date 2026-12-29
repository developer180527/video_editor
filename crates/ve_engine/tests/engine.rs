use std::sync::Arc;
use platform_headless::NoMedia;
use ve_engine::*;
use ve_model::*;
use ve_time::{Time, TimeRange};

fn engine(dir: &std::path::Path) -> Engine {
    let mut e = Engine::new(platform_headless::platform(dir, Arc::new(NoMedia)));
    e.new_project("Test");
    e
}

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn add_generator_clip(e: &mut Engine, start: i64, len: i64) -> ClipId {
    let snap = e.snapshot();
    let seq = snap.active().unwrap();
    let clip = Clip {
        id: ClipId::new(),
        name: "Bars".into(),
        source: ClipSource::Generator {
            plugin: PluginRef { api: PluginApi::Builtin, id: "bars".into(), major_version: 1 },
        },
        source_range: TimeRange::new(Time::ZERO, Time::from_seconds(len)),
        timeline_start: Time::from_seconds(start),
        enabled: true,
        link: None,
        effects: Default::default(),
        retime: Default::default(),
        transition_in: None,
        transition_out: None,
        channels: Vec::new(),
    };
    let id = clip.id;
    e.execute(Command::AddClip { sequence: seq.id, track: seq.tracks[0].id, clip: Arc::new(clip) }).unwrap();
    id
}

#[test]
fn edit_undo_redo_through_the_api() {
    let mut e = engine(&tmp("edit"));
    let c = add_generator_clip(&mut e, 0, 5);
    assert_eq!(e.snapshot().active().unwrap().duration(), Time::from_seconds(5));
    assert_eq!(e.undo_label(), Some("Add Clip"));
    let held = e.snapshot();
    assert!(e.undo());
    assert!(e.snapshot().find_clip(c).is_none());
    assert!(held.find_clip(c).is_some(), "a snapshot taken earlier is unaffected");
    assert!(e.redo());
    assert!(e.snapshot().find_clip(c).is_some());
    assert!(e.drain_events().contains(&Event::ProjectChanged));
}

#[test]
fn save_and_open_round_trip() {
    let dir = tmp("save");
    let mut e = engine(&dir);
    add_generator_clip(&mut e, 2, 3);
    assert!(e.is_dirty());
    let file = MediaRef(format!("file:{}", dir.join("p.veproj").display()));
    e.save_as(file.clone()).unwrap();
    assert!(!e.is_dirty());
    let saved = e.snapshot();

    let mut other = engine(&dir);
    other.open(file).unwrap();
    assert_eq!(*other.snapshot(), *saved);
}

#[test]
fn import_without_a_media_backend_fails_cleanly() {
    let dir = tmp("import");
    std::fs::write(dir.join("x.mov"), b"not really").unwrap();
    let mut e = engine(&dir);
    let before = e.snapshot();
    assert!(e.import(dir.join("x.mov").to_str().unwrap()).is_err());
    assert_eq!(*e.snapshot(), *before);
}

#[test]
fn playback_and_frame_plan() {
    let mut e = engine(&tmp("play"));
    let c = add_generator_clip(&mut e, 1, 3);
    e.seek(Time::from_seconds(2));
    let plan = e.frame_plan(Quality::FULL).unwrap();
    assert_eq!(plan.layers.len(), 1);
    assert_eq!(plan.layers[0].clip, c);
    assert_eq!(plan.layers[0].clip_time, Time::from_seconds(1));
    e.play(1.0);
    assert!(e.is_playing());
    e.stop();
    assert!(!e.is_playing());
}

#[test]
fn threaded_client_round_trip() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tmp("client");
    let wakes = Arc::new(AtomicUsize::new(0));
    let w = wakes.clone();
    let client = engine(&dir).spawn(Arc::new(move || {
        w.fetch_add(1, Ordering::SeqCst);
    }));
    let seq = client.snapshot().active().unwrap().clone();
    let clip = Clip {
        id: ClipId::new(),
        name: "c".into(),
        source: ClipSource::Generator { plugin: PluginRef { api: PluginApi::Builtin, id: "bars".into(), major_version: 1 } },
        source_range: TimeRange::new(Time::ZERO, Time::from_seconds(2)),
        timeline_start: Time::ZERO,
        enabled: true,
        link: None,
        effects: Default::default(),
        retime: Default::default(),
        transition_in: None,
        transition_out: None,
        channels: Vec::new(),
    };
    client.execute(Command::AddClip { sequence: seq.id, track: seq.tracks[0].id, clip: Arc::new(clip) });
    // Seek applies locally at once.
    client.seek(Time::from_seconds(1));
    assert_eq!(client.playhead(), Time::from_seconds(1));
    // The edit arrives once the engine thread has run it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while client.published().undo_label.is_none() {
        assert!(std::time::Instant::now() < deadline, "engine never published");
        std::thread::yield_now();
    }
    assert_eq!(client.published().undo_label.as_deref(), Some("Add Clip"));
    assert!(wakes.load(Ordering::SeqCst) > 0);
    // Intrinsic effects are registered.
    assert!(client.plugins().find_id(PluginApi::Builtin, "ve.motion").is_some());
}

#[test]
fn make_clip_attaches_intrinsics() {
    let e = engine(&tmp("intrinsics"));
    let asset = Asset {
        id: AssetId::new(),
        name: "a.mov".into(),
        media: MediaRef("file:a.mov".into()),
        info: Some(MediaInfo {
            duration: Time::from_seconds(3),
            video: Some(VideoStreamInfo::new(1280, 720, ve_time::Rate::FPS_25, "h264")),
            audio: Vec::new(),
        }),
        variants: Vec::new(),
        marks: Default::default(),
    };
    let fmt = SequenceFormat::default();
    let c = make_clip(e.plugins(), &fmt, &asset, TrackKind::Video, Time::from_seconds(3), None);
    assert_eq!(c.effects.len(), 2);
    let motion = &c.effects[0];
    assert_eq!(motion.params["position"], Param::Constant(Value::Vec2([960.0, 540.0])));
    assert_eq!(motion.params["anchor"], Param::Constant(Value::Vec2([640.0, 360.0])));
}

#[test]
fn save_replaces_the_file_whole() {
    let dir = tmp("atomic");
    let mut e = engine(&dir);
    let path = dir.join("p.veproj");
    let file = MediaRef(format!("file:{}", path.display()));
    add_generator_clip(&mut e, 0, 1);
    e.save_as(file.clone()).unwrap();
    add_generator_clip(&mut e, 2, 1);
    e.save_as(file.clone()).unwrap();
    // No temporary files left beside it, and it reads back as the latest.
    let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.iter().filter(|n| n.to_string_lossy().contains(".tmp")).count(), 0, "{names:?}");
    let mut other = engine(&dir);
    other.open(file).unwrap();
    assert_eq!(*other.snapshot(), *e.snapshot());
    // A save that cannot happen leaves the old file as it was.
    let before = std::fs::read(&path).unwrap();
    let blocked = MediaRef(format!("file:{}", path.join("inside-a-file.veproj").display()));
    assert!(e.save_as(blocked).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn autosave_writes_unsaved_changes_only() {
    let dir = tmp("autosave");
    let mut e = engine(&dir);
    assert!(!e.autosave().unwrap(), "nothing to autosave in a fresh project");
    add_generator_clip(&mut e, 0, 2);
    assert!(e.autosave().unwrap());
    assert!(!e.autosave().unwrap(), "unchanged since the last autosave");
    let auto = e.autosave_ref().unwrap();
    let path = platform_headless::FileStorage::path_of(&auto).unwrap();
    assert!(path.starts_with(dir.join("data/Autosave")), "{}", path.display());
    // The autosave is a project file like any other.
    let mut other = engine(&dir);
    other.open(auto).unwrap();
    assert_eq!(*other.snapshot(), *e.snapshot());
    // Saving for real retires it.
    e.save_as(MediaRef(format!("file:{}", dir.join("p.veproj").display()))).unwrap();
    assert!(!path.exists());
}

/// Dropping a file with more audio streams than the sequence has audio
/// tracks: tracks are added, and every stream gets a linked clip.
#[test]
fn every_audio_stream_gets_a_track_and_a_clip() {
    let mut e = engine(&tmp("streams"));
    let stream = |layout: &str, channels| AudioStreamInfo { sample_rate: 48_000, channels, codec: "pcm_s24le".into(), layout: layout.into(), decodable: true };
    let asset = Asset {
        id: AssetId::new(),
        name: "cam.mxf".into(),
        media: MediaRef("file:cam.mxf".into()),
        info: Some(MediaInfo {
            duration: Time::from_seconds(4),
            video: Some(VideoStreamInfo::new(1920, 1080, ve_time::Rate::FPS_25, "h264")),
            audio: vec![stream("mono", 1), stream("mono", 1), stream("mono", 1), stream("stereo", 2)],
        }),
        variants: Vec::new(),
        marks: Default::default(),
    };
    e.execute(Command::AddAsset { asset: Arc::new(asset.clone()) }).unwrap();
    let before = e.snapshot();
    let seq = before.active().unwrap().clone(); // V1 V2 A1 A2
    let (adds, items) = clips_for_asset(e.plugins(), &seq, &asset, Time::from_seconds(4), None, None);
    assert_eq!((adds.len(), items.len()), (2, 5), "A3 and A4 added; picture + 4 streams");
    let with_tracks = Command::Batch { label: String::new(), commands: adds.clone() }.apply(&before).unwrap().project;
    let edit = edit::overwrite(&with_tracks, seq.id, Time::ZERO, &items).unwrap();
    e.execute(Command::Batch { label: "Overwrite".into(), commands: adds.into_iter().chain([edit]).collect() }).unwrap();

    let snap = e.snapshot();
    let seq = snap.active().unwrap();
    let audio: Vec<_> = seq.tracks.iter().filter(|t| t.kind == TrackKind::Audio).collect();
    assert_eq!(audio.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["A1", "A2", "A3", "A4"]);
    let streams: Vec<u32> = audio
        .iter()
        .map(|t| match &t.clips[0].source {
            ClipSource::Asset { audio_stream, .. } => *audio_stream,
            _ => panic!(),
        })
        .collect();
    assert_eq!(streams, [0, 1, 2, 3]);
    let link = seq.tracks[0].clips[0].link;
    assert!(link.is_some() && audio.iter().all(|t| t.clips[0].link == link), "all linked to the picture");
    // One undo step takes it all back, tracks included.
    assert!(e.undo());
    assert_eq!(*e.snapshot(), *before);
}

/// A clip cannot name an audio stream its media does not have.
#[test]
fn clips_must_name_an_existing_stream() {
    let mut e = engine(&tmp("badstream"));
    let asset = Asset {
        id: AssetId::new(),
        name: "a.wav".into(),
        media: MediaRef("file:a.wav".into()),
        info: Some(MediaInfo { duration: Time::from_seconds(1), video: None, audio: vec![AudioStreamInfo { sample_rate: 48_000, channels: 2, codec: "pcm".into(), layout: "stereo".into(), decodable: true }] }),
        variants: Vec::new(),
        marks: Default::default(),
    };
    e.execute(Command::AddAsset { asset: Arc::new(asset.clone()) }).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap();
    let mut clip = make_clip(e.plugins(), &seq.format, &asset, TrackKind::Audio, Time::from_seconds(1), None);
    clip.source = ClipSource::Asset { asset: asset.id, audio_stream: 1 };
    let err = e.execute(Command::AddClip { sequence: seq.id, track: seq.tracks[2].id, clip: Arc::new(clip) }).unwrap_err();
    assert!(matches!(err, CommandError::Invalid(ModelError::MissingAudioStream(_))), "{err:?}");
}

/// Every schema-3 feature survives a save and an open unchanged.
#[test]
fn new_features_round_trip_through_the_file() {
    let dir = tmp("schema3");
    let mut e = engine(&dir);
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    // A nested sequence holding a sped-up, reversed generator with a fade.
    let mut inner_clip = make_generator_clip(e.plugins(), &seq.format, &intrinsic::plugin_ref(intrinsic::BARS), Time::from_seconds(4)).unwrap();
    inner_clip.retime = Retime::Remap(vec![RemapKey { time: Time::ZERO, offset: Time::from_seconds(2) }, RemapKey { time: Time::from_seconds(4), offset: Time::ZERO }]);
    inner_clip.transition_in = Some(Arc::new(Transition {
        id: EffectId::new(),
        plugin: intrinsic::plugin_ref(intrinsic::DIP_TO_BLACK),
        before: Time::ZERO,
        after: Time::from_seconds(1),
        params: OrdMap::new(),
    }));
    let mut v1 = Track::new(TrackKind::Video, "V1");
    v1.clips.push_back(Arc::new(inner_clip));
    let mut a1 = Track::new(TrackKind::Audio, "A1");
    a1.layout = ChannelLayout::Mono;
    let inner = Sequence::new("Nest", seq.format.clone(), [v1, a1]);
    e.execute(Command::AddSequence { sequence: Arc::new(inner.clone()) }).unwrap();
    let mut outer = make_sequence_clip(e.plugins(), &seq.format, &inner, TrackKind::Video, None);
    outer.source = ClipSource::Sequence { sequence: inner.id, angle: Some(0) };
    outer.retime = Retime::Speed(Ratio::new(24000, 25025));
    e.execute(Command::AddClip { sequence: seq.id, track: seq.tracks[0].id, clip: Arc::new(outer) }).unwrap();
    // Marks, a proxy, a track layout.
    let marker = Marker {
        id: MarkerId::new(),
        time: Time::from_seconds(1),
        duration: Time::ZERO,
        name: "Chapter 1".into(),
        comment: String::new(),
        color: MarkerColor::Blue,
        kind: MarkerKind::Chapter,
    };
    let marks = Marks { in_point: Some(Time::from_seconds(1)), out_point: None, markers: [marker].into_iter().collect() };
    e.execute(Command::SetMarks { owner: MarksOwner::Sequence(seq.id), marks }).unwrap();
    let mut asset = Asset::new("a.mov", MediaRef("file:a.mov".into()), None);
    asset.variants.push(MediaVariant { kind: VariantKind::Proxy, media: MediaRef("file:a_proxy.mov".into()), width: 960, height: 540 });
    e.execute(Command::AddAsset { asset: Arc::new(asset) }).unwrap();
    e.execute(Command::SetTrackLayout { sequence: seq.id, track: seq.tracks[3].id, layout: ChannelLayout::Mono }).unwrap();

    let file = MediaRef(format!("file:{}", dir.join("p.veproj").display()));
    e.save_as(file.clone()).unwrap();
    let mut other = engine(&dir);
    other.open(file).unwrap();
    assert_eq!(*other.snapshot(), *e.snapshot());
}

#[test]
fn a_sequence_cannot_contain_itself() {
    let mut e = engine(&tmp("cycle"));
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let inner = Sequence::new("Inner", seq.format.clone(), [Track::new(TrackKind::Video, "V1")]);
    e.execute(Command::AddSequence { sequence: Arc::new(inner.clone()) }).unwrap();
    // Outer holds Inner…
    let c = make_sequence_clip(e.plugins(), &seq.format, &inner, TrackKind::Video, None);
    e.execute(Command::AddClip { sequence: seq.id, track: seq.tracks[0].id, clip: Arc::new(c) }).unwrap();
    // …so Inner may not hold Outer.
    let back = make_sequence_clip(e.plugins(), &seq.format, &seq, TrackKind::Video, None);
    let err = e.execute(Command::AddClip { sequence: inner.id, track: inner.tracks[0].id, clip: Arc::new(back) }).unwrap_err();
    assert!(matches!(err, CommandError::Invalid(ModelError::NestingCycle(_))), "{err:?}");
}

/// The Source monitor: an asset plays as a sequence of its own, with its
/// own playhead; switching monitors keeps each one's position.
#[test]
fn the_source_monitor_has_its_own_playhead() {
    let mut e = engine(&tmp("source-monitor"));
    let stream = AudioStreamInfo { sample_rate: 48_000, channels: 2, codec: "pcm".into(), layout: "stereo".into(), decodable: true };
    let asset = Asset {
        id: AssetId::new(),
        name: "cam.mov".into(),
        media: MediaRef("file:cam.mov".into()),
        info: Some(MediaInfo {
            duration: Time::from_seconds(10),
            video: Some(VideoStreamInfo::new(3840, 2160, ve_time::Rate::FPS_25, "h264")),
            audio: vec![stream.clone(), stream],
        }),
        variants: Vec::new(),
        marks: Marks { in_point: Some(Time::from_seconds(2)), ..Default::default() },
    };
    e.execute(Command::AddAsset { asset: Arc::new(asset.clone()) }).unwrap();
    add_generator_clip(&mut e, 0, 8);
    e.seek(Time::from_seconds(1)); // the program playhead

    e.set_source(asset.id).unwrap();
    assert_eq!(e.viewer(), Viewer::Source);
    assert_eq!(e.playhead(), Time::from_seconds(2), "opens at its in point");
    let s = e.source().unwrap();
    assert_eq!(s.duration(), Time::from_seconds(10));
    assert_eq!((s.sequence.format.width, s.sequence.format.rate), (3840, ve_time::Rate::FPS_25), "the asset's own format");
    let audio = s.sequence.tracks.iter().filter(|t| t.kind == TrackKind::Audio && !t.clips.is_empty()).count();
    assert_eq!(audio, 2, "every audio stream plays");
    assert!(!e.snapshot().sequences.contains_key(&s.sequence.id), "not part of the project");
    assert_eq!(e.transport().end, Time::from_seconds(10));

    e.seek(Time::from_seconds(5));
    let (active, parked) = (e.transport().clone(), e.parked().clone());
    // Back to the program: its playhead is where it was.
    e.adopt_viewer(Viewer::Program, parked, active);
    assert_eq!(e.playhead(), Time::from_seconds(1));
    assert_eq!(e.parked().position_at(Clocks { audio: None, monotonic: ve_ports::clock_now() }), Time::from_seconds(5));

    // Removing the asset empties the Source monitor.
    e.execute(Command::RemoveAsset { asset: asset.id }).unwrap();
    assert!(e.source().is_none());
    assert_eq!(e.viewer(), Viewer::Program);
}

/// A voice-over through the client: the (stand-in) microphone records a
/// take into Documents/Recordings, which lands on the armed audio track
/// where recording began, as long as it ran.
#[test]
fn voice_over_records_onto_the_armed_track() {
    let dir = tmp("voice-over");
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("Test");
    let client = e.spawn(Arc::new(|| {}));
    let a1 = client.snapshot().active().unwrap().tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap().id;
    client.start_recording(a1, Time::from_seconds(1)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    let status = client.recording().expect("recording");
    assert_eq!(status.track, a1);
    assert!(status.elapsed > Time::from_ticks(ve_time::TICKS_PER_SECOND / 5), "{:?}", status.elapsed);
    assert!(status.peak > 0.2, "the input is metered: {}", status.peak);
    client.stop_recording().unwrap();
    assert!(client.recording().is_none());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let clip = loop {
        let snap = client.snapshot();
        let track = snap.active().unwrap().tracks.iter().find(|t| t.id == a1).unwrap().clone();
        if let Some(c) = track.clips.front() {
            break c.clone();
        }
        assert!(std::time::Instant::now() < deadline, "the take never reached the track");
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_eq!(clip.timeline_start, Time::from_seconds(1));
    let secs = clip.source_range.duration.as_seconds_f64();
    assert!((0.25..1.0).contains(&secs), "the take is as long as it ran: {secs} s");
    let asset = client.snapshot().assets.values().next().unwrap().clone();
    assert_eq!(asset.name, "Voice-over 1.wav");
    let info = asset.info.as_ref().unwrap();
    assert_eq!(info.audio.len(), 1);
    assert_eq!(info.audio[0].channels, 1);
}

fn autosaves(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("data/Autosave")).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    v.sort();
    v
}

/// A session that ends without saving leaves its work to the next one:
/// unsaved, still belonging to its file, gone from the folder once saved.
/// A running editor's is never offered.
#[test]
fn unsaved_work_is_recovered_after_a_crash() {
    let dir = tmp("recover");
    let file = MediaRef(format!("file:{}", dir.join("Film.veproj").display()));
    let mut e = engine(&dir);
    e.enable_recovery();
    add_generator_clip(&mut e, 0, 2);
    e.save_as(file.clone()).unwrap();
    let saved = e.snapshot();
    add_generator_clip(&mut e, 5, 2);
    assert!(e.autosave().unwrap());
    let lost = e.snapshot();

    let mut next = engine(&dir);
    assert!(next.recoverable().is_empty(), "its editor still runs");
    drop(e); // a crash: nothing saved, nothing tidied
    let mut found = next.recoverable();
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].name.as_str(), &found[0].file), ("Test", &Some(file.clone())));
    assert!(found[0].saved.is_some());
    assert!(engine(&dir).recoverable().is_empty(), "offered by one editor at a time");

    next.recover(found.remove(0)).unwrap();
    assert_eq!(*next.snapshot(), *lost);
    assert!(next.is_dirty(), "recovered is not saved");
    assert_eq!(next.file(), Some(&file));
    // It crashes again before anything is saved: still there.
    drop(next);
    let mut last = engine(&dir);
    let r = last.recoverable().remove(0);
    last.recover(r).unwrap();
    let mut check = engine(&dir);
    check.open(file.clone()).unwrap();
    assert_eq!(*check.snapshot(), *saved, "the file itself is untouched until saved");
    last.save_as(file.clone()).unwrap();
    check.open(file).unwrap();
    assert_eq!(*check.snapshot(), *lost);
    assert!(!autosaves(&dir).iter().any(|f| !f.ends_with(".lock")), "{:?}", autosaves(&dir));
}

/// Damaged work is reported and kept; discarded work is gone. An autosave
/// from before there were notes beside them is found by its name.
#[test]
fn recovery_copes_with_damage_and_old_autosaves() {
    let dir = tmp("recover_old");
    let folder = dir.join("data/Autosave");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(format!("Old One.{}.veproj", SequenceId::new())), b"{ cut sho").unwrap();
    std::fs::write(folder.join("notes.txt"), b"not ours").unwrap();
    std::fs::write(folder.join(".x.veproj.1.tmp"), b"half").unwrap();
    let mut e = engine(&dir);
    let mut found = e.recoverable();
    assert_eq!(found.iter().map(|r| (r.name.as_str(), r.file.is_none())).collect::<Vec<_>>(), [("Old One", true)]);
    let before = e.snapshot();
    assert!(e.recover(found.remove(0)).is_err());
    assert_eq!(*e.snapshot(), *before, "what was open stays open");
    let again = e.recoverable().remove(0);
    e.discard(again).unwrap();
    assert_eq!(autosaves(&dir), [".x.veproj.1.tmp", "notes.txt"]);
}

/// The app's own ways of ending: quitting, another project opened over
/// unsaved work, and iPadOS suspending it. Tools leave nothing.
#[test]
fn leaving_the_app_keeps_unsaved_work() {
    let dir = tmp("recover_quit");
    let start = |keep: bool| {
        let mut e = engine(&dir);
        if keep {
            e.enable_recovery();
        }
        add_generator_clip(&mut e, 0, 2);
        e.spawn(Arc::new(|| {}))
    };
    drop(start(false));
    assert!(autosaves(&dir).is_empty(), "a tool's work is its own");
    let client = start(true);
    assert!(client.recoverable().is_empty());
    client.backgrounded();
    assert_eq!(autosaves(&dir).len(), 3, "project, note and lock: {:?}", autosaves(&dir));
    client.foregrounded();
    drop(client);
    assert_eq!(autosaves(&dir).len(), 2, "let go of on quitting: {:?}", autosaves(&dir));
    let client = start(true);
    assert_eq!(client.recoverable().len(), 1);
    client.new_project("Another"); // over unsaved work
    client.recover(0);
    assert!(client.recoverable().is_empty());
    client.shut_down();
    drop(client);
    assert_eq!(engine(&dir).recoverable().len(), 2, "both the recovered one and the one closed");
}

/// Nothing announces a crash: work is on disk seconds after the last edit.
#[test]
fn edits_are_autosaved_once_the_editor_is_left_alone() {
    let dir = tmp("recover_quiet");
    let mut e = engine(&dir);
    e.enable_recovery();
    add_generator_clip(&mut e, 0, 2);
    let client = e.spawn(Arc::new(|| {}));
    let start = std::time::Instant::now();
    while !autosaves(&dir).iter().any(|f| f.ends_with(".veproj")) {
        assert!(start.elapsed().as_secs() < 30, "never autosaved");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(client.published().dirty, "autosaved is not saved");
}

/// Captions in from a file and out to one, through the project file between.
#[test]
fn captions_import_save_and_export() {
    let dir = tmp("captions");
    let mut e = engine(&dir);
    add_generator_clip(&mut e, 0, 10);
    // The third runs into the second; the last runs past the film.
    let srt = "1\n00:00:01,000 --> 00:00:02,500\nHello\n\n2\n00:00:04,000 --> 00:00:06,000\nTwo\nlines\n\n3\n00:00:02,500 --> 00:00:05,000\nEarly\n\n4\n00:00:09,000 --> 00:00:12,000\n{\\an8}Late\n";
    std::fs::write(dir.join("film.pt-BR.srt"), srt).unwrap();
    e.drain_events();
    e.import_any(dir.join("film.pt-BR.srt").to_str().unwrap()).unwrap();
    let said: Vec<String> = e.drain_events().into_iter().filter_map(|e| if let Event::Note(n) = e { Some(n) } else { None }).collect();
    assert_eq!(said, ["4 captions imported from film.pt-BR.srt. 1 caption overlapped another and was joined or shortened."]);

    let snap = e.snapshot();
    let seq = snap.active().unwrap();
    let t = seq.tracks.last().unwrap().clone();
    assert_eq!((t.kind, t.name.as_str(), t.captions.as_ref().unwrap().language.as_str()), (TrackKind::Caption, "C1", "pt-BR"));
    assert_eq!(t.clips.iter().map(|c| c.caption().unwrap()).collect::<Vec<_>>(), ["Hello", "Early", "Two\nlines", "Late"]);
    assert_eq!(t.clips[1].timeline_range().end(), Time::from_seconds(4), "ends where the next begins");
    assert_eq!(seq.duration(), Time::from_seconds(10), "captions do not lengthen the film");

    // Through a save and an open.
    let file = MediaRef(format!("file:{}", dir.join("p.veproj").display()));
    e.save_as(file.clone()).unwrap();
    let mut again = engine(&dir);
    again.open(file).unwrap();
    assert_eq!(*again.snapshot(), *snap);

    let out = dir.join("out.vtt");
    again.export_captions(t.id, &MediaRef(format!("file:{}", out.display())), CaptionFormat::Vtt).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(text.starts_with("WEBVTT\n\n00:00:01.000 --> 00:00:02.500\nHello\n\n") && text.contains("00:00:09.000 --> 00:00:12.000 line:5%\nLate\n"), "{text}");

    // One undo step; and a file that is no caption file says so.
    assert_eq!(e.undo_label(), Some("Import Captions"));
    e.undo();
    assert!(e.snapshot().active().unwrap().tracks.iter().all(|t| t.kind != TrackKind::Caption));
    std::fs::write(dir.join("bad.srt"), "nothing here").unwrap();
    assert_eq!(e.import_any(dir.join("bad.srt").to_str().unwrap()).unwrap_err().to_string(), "no captions found in it");
    // A letter the picture cannot show is worth a warning. (U+0378 is not
    // assigned: no font has it.)
    std::fs::write(dir.join("zh.srt"), "1\n00:00:01,000 --> 00:00:02,000\nA\u{378}\n").unwrap();
    e.drain_events();
    e.import_any(dir.join("zh.srt").to_str().unwrap()).unwrap();
    assert!(e.drain_events().iter().any(|e| matches!(e, Event::Error(m) if m.contains('\u{378}'))));
}

#[test]
fn nesting_leaves_captions_behind() {
    let mut e = engine(&tmp("nest-captions"));
    let bars = add_generator_clip(&mut e, 0, 5);
    let seq = e.snapshot().active().unwrap().id;
    let cue = captions::Cue { range: TimeRange::new(Time::ZERO, Time::from_seconds(1)), text: "Hi".into(), place: None };
    let (track, cmd) = caption_edit::add_track(&e.snapshot(), seq, Default::default(), &[cue]).unwrap();
    e.execute(cmd).unwrap();
    let snap = e.snapshot();
    let caption = snap.active().unwrap().track(track).unwrap().1.clips[0].id;
    let plugins = e.plugins().clone();
    let make = |s: &Sequence, k, l| make_sequence_clip(&plugins, &SequenceFormat::default(), s, k, l);
    e.execute(edit::nest(&snap, seq, &[bars, caption], "Nest", make).unwrap()).unwrap();
    let after = e.snapshot();
    assert!(after.active().unwrap().track(track).unwrap().1.clips.iter().any(|c| c.id == caption), "still captions this film");
    assert!(edit::nest(&snap, seq, &[caption], "Nest", make).is_err(), "nothing else to nest");
}

/// A font the user adds is kept, and is there the next time.
#[test]
fn added_fonts_are_kept() {
    let dir = tmp("fonts");
    let font = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/libgui/assets/Inter.ttf");
    std::fs::copy(font, dir.join("Mine.TTF")).unwrap();
    std::fs::write(dir.join("Bad.otf"), "no font").unwrap();
    let mut e = engine(&dir);
    e.drain_events();
    e.import_any(dir.join("Mine.TTF").to_str().unwrap()).unwrap();
    assert!(e.drain_events().iter().any(|e| matches!(e, Event::Note(n) if n.starts_with("Font added: Inter"))));
    assert!(e.snapshot().assets.is_empty(), "no clip in the bin");
    assert!(e.import_any(dir.join("Bad.otf").to_str().unwrap()).unwrap_err().to_string().contains("Bad.otf is not a font"));
    let before = text::generation();
    let kept = engine(&dir);
    assert!(text::generation() > before, "read again at the next start");
    drop(kept);
}
