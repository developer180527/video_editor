use super::*;
use ve_model::RemapKey;

const R: Rate = Rate::FPS_23_976;

fn f(n: i64) -> Time {
    at_frame(n, R)
}

fn on(media: usize, start: i64, long: i64, begins: i64) -> Clip {
    Clip { name: format!("Shot & <{media}>"), ..Clip::new(What::Media { media, stream: 0 }, f(start), f(long), f(begins)) }
}

fn lane(sound: bool, n: usize, clips: Vec<Clip>) -> Lane {
    Lane { sound, name: format!("{}{n}", if sound { "A" } else { "V" }), enabled: true, clips }
}

/// Two shots with their sound, a dissolve between them; a small one over
/// them; music under; at a rate that is no whole number.
fn film() -> Cut {
    let media = |name: &str, video: bool, start: i64, audio: Vec<u16>| Media {
        name: name.into(),
        path: Some(format!("/Volumes/My Disk/Tag 1/{name}")),
        duration: Some(f(2400)),
        start: Some(f(start)),
        rate: Some(R),
        size: video.then_some([3840, 2160]),
        video,
        audio,
    };
    let linked = |mut c: Clip, n| {
        c.link = Some(n);
        c
    };
    let v = [linked(on(0, 24, 96, 480), 1), Clip { dissolve_in: Some((f(12), f(12))), ..linked(on(1, 120, 72, 100), 2) }];
    let a = v.clone().map(|c| Clip { dissolve_in: None, ..c });
    let small = Clip { look: Look { opacity: 50.0, offset: [480.0, -270.0], scale: Some(25.0), rotation: 10.0, ..Look::default() }, ..on(2, 48, 48, 0) };
    let music = Clip { look: Look { volume_db: -6.0, ..Look::default() }, ..on(3, 0, 192, 240) };
    let marks = vec![Mark { time: f(60), duration: Time::ZERO, name: "Look here".into(), comment: "\"Really\"".into(), color: MarkerColor::Green }];
    Cut {
        media: vec![media("A001 Grün.mov", true, 86400, vec![2]), media("A002.mov", true, 90000, vec![2]), media("cut in.mov", true, 0, vec![]), media("music.wav", false, 0, vec![2])],
        sequences: vec![Seq { name: "Film \"1\"".into(), rate: R, size: [1920, 1080], start: Time::ZERO, tracks: vec![lane(false, 1, v.to_vec()), lane(false, 2, vec![small]), lane(true, 1, a.to_vec()), lane(true, 2, vec![music])], marks }],
    }
}

fn there_and_back(cut: &Cut, format: Format) -> (Cut, Notes, String) {
    let (text, notes) = write(cut, format);
    let (back, _) = read(&text, format, cut.sequences[0].rate).unwrap_or_else(|e| panic!("{format:?}: {e}\n{text}"));
    (back, notes, text)
}

/// What matters of a sequence's clips: name of the media, stream, start,
/// length, where it begins, dissolves; in frames.
type Seen = (bool, Vec<(String, usize, i64, i64, i64, Option<(i64, i64)>)>);
fn seen(c: &Cut, s: usize) -> Vec<Seen> {
    let r = c.sequences[s].rate;
    let name = |w: &What| match w {
        What::Media { media, stream } => (c.media[*media].name.clone(), *stream),
        What::Nest(i) => (format!("nest {}", c.sequences[*i].name), 0),
        What::Title { text, .. } => (text.clone(), 0),
        w => (format!("{w:?}"), 0),
    };
    let of = |c: &Clip| {
        let (n, k) = name(&c.what);
        (n, k, frames(c.start, r), frames(c.duration, r), frames(c.begins, r), c.dissolve_in.map(|d| (frames(d.0, r), frames(d.1, r))))
    };
    c.sequences[s].tracks.iter().map(|t| (t.sound, t.clips.iter().map(of).collect())).collect()
}

#[test]
fn an_edit_comes_back_from_each() {
    let cut = film();
    for format in [Format::Otio, Format::Fcpxml, Format::Fcp7] {
        let (back, _, text) = there_and_back(&cut, format);
        assert_eq!(seen(&back, 0), seen(&cut, 0), "{format:?}\n{text}");
        for (m, was) in back.media.iter().map(|m| (m, cut.media.iter().find(|x| x.name == m.name).unwrap())) {
            assert_eq!((&m.path, m.duration, m.start, m.video), (&was.path, was.duration, was.start, was.video), "{format:?}");
        }
        let s = &back.sequences[0];
        assert_eq!((s.name.as_str(), s.rate, s.size), ("Film \"1\"", R, [1920, 1080]), "{format:?}");
        assert_eq!((s.marks[0].time, s.marks[0].name.as_str(), s.marks[0].comment.as_str()), (f(60), "Look here", "\"Really\""), "{format:?}");
        // Picture and its own sound still belong together, and not to others.
        let link = |t: usize, c: usize| s.tracks[t].clips[c].link;
        assert!(link(0, 0).is_some() && link(0, 0) == link(2, 0) && link(0, 1) == link(2, 1) && link(0, 0) != link(0, 1), "{format:?}");
        let (small, music) = (&s.tracks[1].clips[0].look, &s.tracks[3].clips[0].look);
        assert!((small.opacity - 50.0).abs() < 0.1 && (small.scale.unwrap() - 25.0).abs() < 0.1 && (small.rotation - 10.0).abs() < 0.1, "{format:?}: {small:?}");
        assert!((music.volume_db + 6.0).abs() < 0.05, "{format:?}: {music:?}");
        if format != Format::Fcp7 {
            assert!((small.offset[0] - 480.0).abs() < 0.1 && (small.offset[1] + 270.0).abs() < 0.1, "{format:?}: {small:?}");
        }
    }
}

/// An EDL: one picture track, sound, and timecode for everything.
#[test]
fn an_edl_says_what_it_can() {
    let cut = film();
    let (back, notes, text) = there_and_back(&cut, Format::Edl);
    assert!(notes.0.iter().any(|n| n.contains("one video track")), "{notes:?}");
    // At 01:00:01:00 for a second in; the source at its own timecode.
    assert!(text.contains("001  AX       A2    C        00:00:10:00 00:00:18:00 01:00:00:00 01:00:08:00"), "{text}");
    assert!(text.contains("AX       V     C        01:00:20:00 01:00:23:12 01:00:01:00 01:00:04:12"), "{text}");
    assert!(text.contains("AX       V     D    024 01:02:33:16 01:02:37:04 01:00:04:12 01:00:08:00"), "{text}");
    assert!(text.contains("* FROM CLIP NAME: A001 Grün.mov\n"), "{text}");
    // (An EDL's dissolves are all after the cut: it comes 12 frames sooner.
    // Its media's own start it does not say: what is given is timecode.)
    let v = &seen(&back, 0)[0].1;
    assert_eq!((v[0].2, v[0].3, v[0].4), (24, 84, 86400 + 480));
    assert_eq!((v[1].2, v[1].3, v[1].4, v[1].5), (108, 84, 90000 + 88, Some((0, 24))));
    assert_eq!(back.media[1].start, None);
}

#[test]
fn speeds_come_back() {
    let mut cut = film();
    let m = 0;
    let speeds = [(2.0, 480), (0.5, 480), (-1.0, 1000), (-2.5, 2000)];
    cut.sequences[0].tracks = vec![lane(false, 1, speeds.iter().enumerate().map(|(i, (v, b))| Clip { retime: at_speed(*v), ..on(m, i as i64 * 50, 50, *b) }).collect())];
    for format in Format::ALL {
        let (back, _, text) = there_and_back(&cut, format);
        for (i, (c, (v, b))) in back.sequences[0].tracks[0].clips.iter().zip(speeds).enumerate() {
            assert!((c.speed() - v).abs() < 1e-3, "{format:?} {i}: {} for {v}\n{text}", c.speed());
            let first = if format == Format::Edl { 86400 } else { 0 };
            assert!((frames(c.begins, R) - first - b).abs() <= 1, "{format:?} {i}: begins {} for {b}\n{text}", frames(c.begins, R) - first);
        }
    }
    // A ramp, key by key, where it can be said.
    let keys = vec![RemapKey { time: Time::ZERO, offset: Time::ZERO }, RemapKey { time: f(20), offset: f(20) }, RemapKey { time: f(40), offset: f(90) }, RemapKey { time: f(60), offset: f(70) }];
    cut.sequences[0].tracks[0].clips = vec![Clip { retime: Retime::Remap(keys.clone()), ..on(m, 0, 60, 300) }];
    let (back, notes, _) = there_and_back(&cut, Format::Fcpxml);
    let c = &back.sequences[0].tracks[0].clips[0];
    assert_eq!((&c.retime, c.begins), (&Retime::Remap(keys), f(300)));
    assert!(notes.0.is_empty(), "{notes:?}");
    assert!(there_and_back(&cut, Format::Fcp7).1 .0.iter().any(|n| n.contains("average")));
}

#[test]
fn nests_titles_and_streams() {
    let mut cut = film();
    cut.media[0].audio = vec![1, 1, 2];
    let inner = Seq { name: "Inside".into(), rate: R, tracks: vec![lane(false, 1, vec![on(1, 0, 100, 5)]), lane(true, 1, vec![on(1, 0, 100, 5)])], ..Seq::default() };
    let nest = |what| Clip { name: "Inside".into(), link: Some(1), ..Clip::new(what, f(10), f(50), f(20)) };
    let stream = |k| Clip { what: What::Media { media: 0, stream: k }, ..on(0, 100, 30, 7) };
    let title = What::Title { text: "Two\nlines & <more>".into(), font: "Futura".into(), size: 80.0, color: [1.0, 0.5, 0.25, 1.0] };
    cut.sequences[0].tracks = vec![
        lane(false, 1, vec![nest(What::Nest(1))]),
        lane(false, 2, vec![Clip::new(title.clone(), f(30), f(40), Time::ZERO)]),
        lane(true, 1, vec![nest(What::Nest(1)), stream(0)]),
        lane(true, 2, vec![stream(1)]),
        lane(true, 3, vec![stream(2)]),
    ];
    cut.sequences.push(inner);
    for format in [Format::Otio, Format::Fcp7] {
        let mut want = seen(&cut, 0);
        if format == Format::Fcp7 {
            want.remove(1);
        }
        let (back, _, text) = there_and_back(&cut, format);
        assert_eq!(seen(&back, 0), want, "{format:?}\n{text}");
        let What::Nest(i) = back.sequences[0].tracks[0].clips[0].what else { panic!("{format:?}") };
        assert_eq!(seen(&back, i), seen(&cut, 1), "{format:?}");
    }
    // Final Cut's sound comes with all its streams wherever it is cut in.
    let (back, _, text) = there_and_back(&cut, Format::Fcpxml);
    let got = seen(&back, 0);
    assert_eq!(got[..2], seen(&cut, 0)[..2], "{text}");
    assert_eq!(back.sequences[0].tracks[1].clips[0].what, title);
    let What::Nest(i) = back.sequences[0].tracks[0].clips[0].what else { panic!() };
    assert_eq!(seen(&back, i), seen(&cut, 1));
}

/// Valid by Apple's rules, checked by the system's own validator.
#[test]
fn fcpxml_is_valid() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
    std::fs::create_dir_all(&dir).unwrap();
    let mut cut = film();
    let title = What::Title { text: "Hi".into(), font: String::new(), size: 80.0, color: [1.0; 4] };
    cut.sequences[0].tracks[1].clips.push(Clip { look: Look { opacity: 10.0, offset: [3.0, 4.0], ..Look::default() }, ..Clip::new(title, f(100), f(40), Time::ZERO) });
    cut.sequences[0].tracks[1].clips.push(Clip { dissolve_in: Some((Time::ZERO, f(5))), dissolve_out: Some((f(5), Time::ZERO)), retime: at_speed(0.5), enabled: false, ..on(0, 150, 20, 4) });
    cut.sequences[0].tracks[0].clips.push(Clip { ..Clip::new(What::Nest(1), f(192), f(50), f(20)) });
    cut.sequences.push(Seq { name: "Inside".into(), rate: R, tracks: vec![lane(false, 1, vec![on(1, 0, 100, 5)])], ..Seq::default() });
    let (text, _) = write(&cut, Format::Fcpxml);
    let file = dir.join("valid.fcpxml");
    std::fs::write(&file, &text).unwrap();
    let dtd = concat!(env!("CARGO_MANIFEST_DIR"), "/src/fcpxml17.dtd");
    match std::process::Command::new("xmllint").args(["--noout", "--dtdvalid", dtd]).arg(&file).output() {
        Ok(o) => assert!(o.status.success(), "{}\n{text}", String::from_utf8_lossy(&o.stderr)),
        Err(_) => eprintln!("skipped: no xmllint"),
    }
}

/// Files as the others write them, with their own habits.
#[test]
fn others_files_are_read() {
    // Final Cut 1.10: the file in a media-rep, sound in the clip, a sequence
    // that starts at an hour, a title hung on a gap.
    let fcp = r#"<?xml version="1.0"?><!DOCTYPE fcpxml><fcpxml version="1.10"><resources>
      <format id="r1" name="FFVideoFormat1080p25" frameDuration="100/2500s" width="1920" height="1080"/>
      <asset id="r2" name="Clip" start="3600s" duration="20s" hasVideo="1" format="r1" hasAudio="1" audioSources="1" audioChannels="2"><media-rep kind="original-media" src="file:///Users/a/B%C3%A4r.mov"/></asset>
      <effect id="r3" name="Basic Title" uid="x"/></resources>
      <library><event><project name="P"><sequence format="r1" tcStart="3600s"><spine>
        <asset-clip ref="r2" offset="3600s" start="3605s" duration="4s" name="Clip"><asset-clip ref="r2" lane="-1" offset="3606s" start="3601s" duration="2s" srcEnable="audio"/></asset-clip>
        <gap offset="3604s" start="3600s" duration="3s"><title ref="r3" lane="1" offset="3601s" duration="1s"><text><text-style ref="t">Hello</text-style></text></title></gap>
        <mc-clip offset="3607s" duration="1s"/>
      </spine></sequence></project></event></library></fcpxml>"#;
    let (c, notes) = read(fcp, Format::Fcp7, R).unwrap();
    let s = seen(&c, 0);
    assert_eq!(s[0], (false, vec![("Bär.mov".into(), 0, 0, 100, 125, None)]));
    assert_eq!(s[1], (false, vec![("Hello".into(), 0, 125, 25, 0, None)]));
    assert_eq!((&s[2].1[0], &s[3].1[0]), (&("Bär.mov".into(), 0, 0, 100, 125, None), &("Bär.mov".into(), 0, 25, 50, 25, None)));
    assert!(notes.0[0].contains("Multicam"), "{notes:?}");

    // Premiere: a stereo track as two, the file named again by id, a clip
    // before a dissolve that ends at -1.
    let clip = |id: &str, a: i64, b: i64, i: i64, o: i64, file: &str, more: &str| format!("<clipitem id=\"{id}\"><name>x</name><rate><timebase>30</timebase><ntsc>TRUE</ntsc></rate><start>{a}</start><end>{b}</end><in>{i}</in><out>{o}</out>{file}{more}</clipitem>");
    let full = "<file id=\"f\"><name>x.mp4</name><pathurl>file://localhost/C%3a/clips/x.mp4</pathurl><rate><timebase>30</timebase><ntsc>TRUE</ntsc></rate><duration>9000</duration><timecode><rate><timebase>30</timebase><ntsc>TRUE</ntsc></rate><string>01;00;00;00</string><frame>107892</frame></timecode><media><video/><audio><channelcount>2</channelcount></audio></media></file>";
    let sound = |id: &str, k: i64| clip(id, 0, 130, 100, 230, "<file id=\"f\"/>", &format!("<sourcetrack><mediatype>audio</mediatype><trackindex>{k}</trackindex></sourcetrack>"));
    let premiere = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE xmeml><xmeml version=\"4\"><sequence id=\"s\"><name>S</name><rate><timebase>30</timebase><ntsc>TRUE</ntsc></rate><media><video><track>{}<transitionitem><start>90</start><end>110</end><alignment>center</alignment><effect><effectid>Cross Dissolve</effectid></effect></transitionitem>{}</track></video><audio><track>{}</track><track>{}</track></audio></media></sequence></xmeml>",
        clip("1", 0, -1, 100, 210, full, ""),
        clip("2", -1, 200, 400, 510, "<file id=\"f\"/>", ""),
        sound("3", 1),
        sound("4", 2)
    );
    let (c, _) = read(&premiere, Format::Fcp7, R).unwrap();
    assert_eq!(c.media[0].path.as_deref(), Some("C:/clips/x.mp4"));
    let s = seen(&c, 0);
    assert_eq!(s, [(false, vec![("x.mp4".into(), 0, 0, 100, 100, None), ("x.mp4".into(), 0, 100, 100, 410, Some((10, 10)))]), (true, vec![("x.mp4".into(), 0, 0, 130, 100, None)])]);

    // OTIO as Resolve's and older tools': a Clip.1, no metadata of ours.
    let otio = r#"{"OTIO_SCHEMA":"Timeline.1","name":"T","tracks":{"OTIO_SCHEMA":"Stack.1","children":[{"OTIO_SCHEMA":"Track.1","kind":"Video","children":[
      {"OTIO_SCHEMA":"Gap.1","source_range":{"start_time":{"rate":25,"value":0},"duration":{"rate":25,"value":10}}},
      {"OTIO_SCHEMA":"Clip.1","name":"c","source_range":{"start_time":{"rate":25,"value":90010},"duration":{"rate":25,"value":50}},"media_reference":{"OTIO_SCHEMA":"ExternalReference.1","target_url":"/m/c.mov","available_range":{"start_time":{"rate":25,"value":90000},"duration":{"rate":25,"value":500}}}}]}]}}"#;
    let (c, _) = read(otio, Format::Otio, R).unwrap();
    assert_eq!(seen(&c, 0), [(false, vec![("c.mov".to_string(), 0, 10, 50, 10, None)])]);

    // An EDL as conforms get them: reels, a key-less wipe, both channels.
    let edl = "TITLE:  Reel 1\r\nFCM: NON-DROP FRAME\r\n\r\n001  TAPE01   B     C        10:00:00:00 10:00:04:00 01:00:00:00 01:00:04:00\r\n* FROM CLIP NAME:  one.mov\r\n002  TAPE01   V     C        10:00:04:00 10:00:04:00 01:00:04:00 01:00:04:00\r\n002  TAPE02   V     W001 025 05:00:00:00 05:00:02:00 01:00:04:00 01:00:06:00\r\n* FROM CLIP NAME:  one.mov\r\n* TO CLIP NAME:  two.mov\r\nM2   TAPE02       050.0                05:00:00:00\r\n";
    let (c, notes) = read(edl, Format::Edl, Rate::FPS_25).unwrap();
    assert_eq!(seen(&c, 0), [
        (false, vec![("one.mov".into(), 0, 0, 100, 900_000, None), ("two.mov".into(), 0, 100, 50, 450_000, Some((0, 25)))]),
        (true, vec![("one.mov".into(), 0, 0, 100, 900_000, None)]),
    ]);
    assert_eq!(c.sequences[0].tracks[0].clips[1].speed(), 2.0);
    assert!(notes.0[0].contains("Wipes"));
}

/// Damaged, hostile or empty files are refused, not a crash.
#[test]
fn nonsense_is_refused() {
    for format in Format::ALL {
        for text in ["", "{}", "<fcpxml", "<fcpxml/>", "<xmeml/>", "{\"OTIO_SCHEMA\": \"Timeline.1\"}", "001 AX V C 1 2 3 4", "\u{0}\u{1}"] {
            assert!(read(text, format, R).is_err(), "{format:?}: {text}");
        }
        // A good one cut short anywhere, or with its numbers made absurd.
        let (text, _) = write(&film(), format);
        let cuts: Vec<usize> = text.char_indices().map(|c| c.0).step_by(text.len() / 60 + 1).collect();
        for i in cuts {
            let _ = read(&text[..i], format, R);
        }
        for (a, b) in [("24", "99999999999999999999"), ("1", "-7"), ("0", "nan"), ("1001", "0")] {
            let _ = read(&text.replace(a, b), format, R);
        }
    }
}
