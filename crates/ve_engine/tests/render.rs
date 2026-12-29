//! Import → timeline → decode → composite → pixels, with real FFmpeg and a
//! real GPU. Skips without the `ffmpeg` CLI or a GPU.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use ve_engine::*;
use ve_model::*;
use ve_render::Compositor;
use ve_time::{Rate, Time};

/// Make a test clip with the `ffmpeg` CLI, once. Tests run in parallel: a
/// lock makes the others wait for the first, and ffmpeg writes to a
/// temporary name that is renamed into place only when complete, so no test
/// (or other test binary) ever opens a half-written file.
fn generated(name: &str, args: &[&str]) -> Option<PathBuf> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    if p.exists() {
        return Some(p);
    }
    let ext = p.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    let partial = p.with_extension(format!("partial.{}.{ext}", std::process::id()));
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error"])
        .args(args)
        .arg(&partial)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        let _ = std::fs::remove_file(&partial);
        return None;
    }
    std::fs::rename(&partial, &p).ok()?;
    Some(p)
}

/// Wait for `job` to end, calling `each` meanwhile. Fails only when it
/// stops making progress: on a shared CI runner whose GPU is software
/// (WARP) the GPU tests run side by side on a few cores, and a healthy
/// export there was measured at 71% after a minute.
fn finish(job: &ExportState, mut each: impl FnMut()) -> Result<(), String> {
    const STALL: Duration = Duration::from_secs(60);
    let (mut seen, mut since) = (job.progress(), std::time::Instant::now());
    loop {
        if let Some(r) = job.result() {
            return r;
        }
        if job.progress() != seen {
            (seen, since) = (job.progress(), std::time::Instant::now());
        }
        assert!(since.elapsed() < STALL, "export stalled at {:.0}%", seen * 100.0);
        each();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `jobs.wait_idle()`, failing (instead of blocking CI for hours) when no
/// job makes progress or changes state for a minute.
fn wait_idle(jobs: &Jobs) {
    let (tx, rx) = std::sync::mpsc::channel();
    let j = jobs.clone();
    std::thread::spawn(move || {
        j.wait_idle();
        let _ = tx.send(());
    });
    let look = || (jobs.version(), jobs.list().iter().map(|j| (j.progress * 1000.0) as u64).sum::<u64>());
    let (mut seen, mut since) = (look(), std::time::Instant::now());
    while rx.recv_timeout(Duration::from_millis(100)).is_err() {
        if look() != seen {
            (seen, since) = (look(), std::time::Instant::now());
        }
        assert!(since.elapsed() < Duration::from_secs(60), "jobs stalled: {:?}", jobs.list().iter().map(|j| (&j.title, &j.state, j.progress)).collect::<Vec<_>>());
    }
}

fn clip() -> Option<PathBuf> {
    generated("render_src.mov", &["-f", "lavfi", "-i", "smptebars=size=640x360:rate=25:duration=3", "-c:v", "mpeg4", "-q:v", "2"])
}

#[test]
fn import_place_decode_composite() {
    let Some(file) = clip() else { return eprintln!("skipped: no ffmpeg CLI") };
    // CI runners whose software GPU crashes (Windows ARM64) skip GPU tests.
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    // Which GPU the tests got (CI logs: a software adapter where there is no GPU).
    eprintln!("test GPU: {:?}", adapter.get_info());
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("render");
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let asset = e.import(file.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let a = snap.assets[&asset].clone();
    let c = make_clip(e.plugins(), &seq.format, &a, TrackKind::Video, Time::from_seconds(3), None);
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, Arc::new(c))]).unwrap()).unwrap();
    e.seek(Time::from_seconds(1));

    let plan = e.frame_plan(Quality::FULL).unwrap();
    let frame = ve_engine::frame::resolve(&e.snapshot(), plan, e.plugins(), e.video(), Some(Duration::from_secs(5)));
    assert!(frame.complete && frame.layers.len() == 1);
    let mut comp = Compositor::new(&device);
    comp.render(&device, &queue, &frame.plan, &frame.layers, frame.seq_size, frame.space);
    let (w, h, px) = comp.read_output(&device, &queue).unwrap();
    assert_eq!((w, h), (1920, 1080));

    // 640x360 SMPTE bars, scaled to fit the 1080p frame (Motion scale 300%).
    let at = |x: u32, y: u32| {
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };
    // The first bar (75% white) at the left of the picture.
    let first = at(60, 200);
    assert!(first.iter().all(|c| (180..=200).contains(c)), "75% white bar: {first:?}");
    // The second bar is yellow: red and green high, blue low.
    let yellow = at(60 + 276, 200);
    assert!(yellow[0] > 170 && yellow[1] > 170 && yellow[2] < 30, "yellow bar: {yellow:?}");

    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-look/monitor.png");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    let f = std::fs::File::create(&out).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&px).unwrap();
}

#[test]
fn export_h264_with_audio() {
    use ve_ports::{MediaBackend, Resolved};
    let src = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("export_src.mov");
    let made = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "smptebars=size=640x360:rate=25:duration=2"])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2"])
        .args(["-c:v", "mpeg4", "-q:v", "2", "-c:a", "pcm_s16le", "-shortest"])
        .arg(&src)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        return eprintln!("skipped: no ffmpeg CLI");
    }
    // CI runners whose software GPU crashes (Windows ARM64) skip GPU tests.
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    // Which GPU the tests got (CI logs: a software adapter where there is no GPU).
    eprintln!("test GPU: {:?}", adapter.get_info());
    let gpu = pollster::block_on(adapter.request_device(&Default::default())).unwrap();

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("export");
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let asset = e.import(src.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let a = snap.assets[&asset].clone();
    let len = a.info.as_ref().unwrap().duration;
    let link = Some(LinkId::new());
    let items = [
        (seq.tracks[0].id, Arc::new(make_clip(e.plugins(), &seq.format, &a, TrackKind::Video, len, link))),
        (seq.tracks[2].id, Arc::new(make_clip(e.plugins(), &seq.format, &a, TrackKind::Audio, len, link))),
    ];
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &items).unwrap()).unwrap();

    let out = dir.join("out.mp4");
    let client = e.spawn(Arc::new(|| {}));
    let job = client.export(gpu, ExportPreset::H264Mp4, MediaRef(format!("file:{}", out.display())), None);
    let result = finish(&job, || {});
    if let Err(e) = &result {
        if e.contains("encoder works here") {
            // No GPU media engine on this machine (a CI runner); the export
            // pipeline itself is covered with ProRes by the next test.
            return eprintln!("skipped: {e}");
        }
    }
    result.unwrap();
    assert_eq!(job.total, 48, "2 s at 24 fps");

    let ff = media_ffmpeg::Ffmpeg::new();
    let r = Resolved { path: Some(out.clone()), guard: Box::new(()) };
    let info = ff.probe(&r).unwrap();
    let v = info.video.unwrap();
    assert_eq!((v.width, v.height, v.codec.as_str()), (1920, 1080, "h264"));
    assert_eq!(info.audio[0].codec, "aac");
    let secs = info.duration.as_seconds_f64();
    assert!((1.95..2.1).contains(&secs), "{secs}");
    // The picture survived the round trip: the second bar is still yellow.
    let mut d = ff.open_video(&r).unwrap();
    let f = d.next_frame().unwrap().unwrap();
    let ve_ports::CpuPlanes { planes, strides } = f.data.cpu().unwrap();
    let (x, y) = (60 + 276, 200);
    let luma = planes[0][y * strides[0] + x];
    let cb = planes[1][(y / 2) * strides[1] + (x / 2) * 2];
    assert!(luma > 150 && cb < 80, "yellow: high luma, low Cb ({luma}, {cb})");
    // And the audio is there.
    let mut ad = ff.open_audio(&r, 0, 48_000, 2).unwrap();
    let mut peak = 0f32;
    while let Some(b) = ad.next_block().unwrap() {
        peak = b.samples.iter().fold(peak, |m, s| m.max(s.abs()));
    }
    assert!(peak > 0.05, "audio peak {peak}");
}

/// Media gone by export time: the export fails and says which, instead of
/// writing black frames. And it is not disturbed by the preview reading the
/// same source at the same time.
#[test]
fn export_fails_on_missing_media_and_ignores_the_preview() {
    let Some(file) = clip() else { return eprintln!("skipped: no ffmpeg CLI") };
    // CI runners whose software GPU crashes (Windows ARM64) skip GPU tests.
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    // Which GPU the tests got (CI logs: a software adapter where there is no GPU).
    eprintln!("test GPU: {:?}", adapter.get_info());
    let gpu = pollster::block_on(adapter.request_device(&Default::default())).unwrap();

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("export_missing");
    std::fs::create_dir_all(&dir).unwrap();
    let copy = dir.join("will_vanish.mov");
    std::fs::copy(&file, &copy).unwrap();
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let keep = e.import(file.to_str().unwrap()).unwrap();
    let gone = e.import(copy.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let len = Time::from_seconds(2);
    let items = [
        (seq.tracks[0].id, Arc::new(make_clip(e.plugins(), &seq.format, &snap.assets[&keep], TrackKind::Video, len, None))),
        (seq.tracks[1].id, Arc::new(make_clip(e.plugins(), &seq.format, &snap.assets[&gone], TrackKind::Video, len, None))),
    ];
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &items).unwrap()).unwrap();
    let client = e.spawn(Arc::new(|| {}));
    let run = |gpu, name: &str| {
        // ProRes: encoded in software, so this runs on any machine.
        let job = client.export(gpu, ExportPreset::ProResMov, MediaRef(format!("file:{}", dir.join(name).display())), None);
        // The preview keeps asking for the frame at the playhead.
        finish(&job, || {
            client.seek(Time::from_seconds(1));
            let _ = client.frame(Quality::FULL);
        })
    };
    run(gpu.clone(), "ok.mov").unwrap();
    // The file goes away. (Windows will not delete a file the engine has
    // open, so the asset is pointed at where it no longer is instead: the
    // same missing media to an export.)
    let gone_path = dir.join("will_vanish_moved_away.mov");
    let info = client.snapshot().assets[&gone].info.clone();
    client.execute(ve_engine::Command::SetAssetMedia { asset: gone, media: MediaRef(format!("file:{}", gone_path.display())), info });
    let moved = MediaRef(format!("file:{}", gone_path.display()));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while client.snapshot().assets[&gone].media != moved {
        assert!(std::time::Instant::now() < deadline, "relink never landed");
        std::thread::sleep(Duration::from_millis(5));
    }
    let err = run(gpu, "bad.mov").unwrap_err();
    assert!(err.contains("will_vanish.mov"), "{err}");
    assert!(!dir.join("bad.mov").exists(), "no half-written file");
}

/// A 10-bit gradient exported to ProRes keeps far more than 256 levels: the
/// export no longer goes through 8 bits.
#[test]
fn prores_export_keeps_ten_bits() {
    let src = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("grad10.mov");
    let made = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "nullsrc=s=1024x64:d=0.2,format=gray16le,geq=lum='X*64'"])
        .args(["-pix_fmt", "yuv422p10le", "-c:v", "prores_ks", "-profile:v", "3"])
        .arg(&src)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        return eprintln!("skipped: no ffmpeg CLI");
    }
    // CI runners whose software GPU crashes (Windows ARM64) skip GPU tests.
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    // Which GPU the tests got (CI logs: a software adapter where there is no GPU).
    eprintln!("test GPU: {:?}", adapter.get_info());
    if !adapter.features().contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM) {
        return eprintln!("skipped: no 16-bit textures (10-bit sources are read at 8 bits)");
    }
    let desc = wgpu::DeviceDescriptor { required_features: wgpu::Features::TEXTURE_FORMAT_16BIT_NORM, ..Default::default() };
    let gpu = pollster::block_on(adapter.request_device(&desc)).unwrap();

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("export10");
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let asset = e.import(src.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let a = snap.assets[&asset].clone();
    let clip = make_clip(e.plugins(), &seq.format, &a, TrackKind::Video, Time::from_ticks(ve_time::TICKS_PER_SECOND / 10), None);
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, Arc::new(clip))]).unwrap()).unwrap();
    let out = dir.join("grad.mov");
    let client = e.spawn(Arc::new(|| {}));
    let job = client.export(gpu, ExportPreset::ProResMov, MediaRef(format!("file:{}", out.display())), None);
    finish(&job, || {}).unwrap();

    use ve_ports::{MediaBackend, Resolved};
    let mut d = media_ffmpeg::Ffmpeg::new().open_video(&Resolved { path: Some(out), guard: Box::new(()) }).unwrap();
    let f = d.next_frame().unwrap().unwrap();
    assert_eq!(f.format, ve_ports::PixelFormat::P010, "a 10-bit file");
    let ve_ports::CpuPlanes { planes, strides } = f.data.cpu().unwrap();
    let row = &planes[0][540 * strides[0]..540 * strides[0] + 1920 * 2];
    let mut levels: Vec<u16> = row.chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]]) >> 6).collect();
    levels.sort();
    levels.dedup();
    eprintln!("{} distinct 10-bit luma levels across the exported gradient", levels.len());
    assert!(levels.len() > 600, "{} distinct luma levels across the gradient (8-bit export gives ~220)", levels.len());
}

/// Create Proxies on a 1280x720 clip: a 540p H.264 file appears under
/// Documents/Proxies, is attached to the asset as its proxy, matches the
/// original's length and rate, and shows the same picture.
#[test]
fn create_proxies_makes_and_attaches_a_small_copy() {
    use ve_ports::{MediaBackend, Resolved};
    let Some(src) = generated("proxy_src.mov", &["-f", "lavfi", "-i", "smptebars=size=1280x720:rate=25:duration=2", "-c:v", "mpeg4", "-q:v", "2"]) else {
        return eprintln!("skipped: no ffmpeg CLI");
    };
    // CI runners whose software GPU crashes (Windows ARM64) skip GPU tests.
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    // Which GPU the tests got (CI logs: a software adapter where there is no GPU).
    eprintln!("test GPU: {:?}", adapter.get_info());
    let gpu = pollster::block_on(adapter.request_device(&Default::default())).unwrap();

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("proxies");
    let _ = std::fs::remove_dir_all(&dir);
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let asset = e.import(src.to_str().unwrap()).unwrap();
    let client = e.spawn(Arc::new(|| {}));
    client.enable_jobs(gpu, None);
    let ids = client.queue_proxies(vec![asset], 540);
    assert_eq!(ids.len(), 1);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    wait_idle(client.jobs());
    let job = client.jobs().list().into_iter().find(|j| j.id == ids[0]).unwrap();
    assert_eq!((job.kind, job.title.as_str()), ("Proxy", "proxy_src.mov"));
    assert_eq!(job.state, JobState::Done, "{:?}", job.state);
    let path = job.detail.clone();
    assert!(path.ends_with("Proxies/proxy_src Proxy.mp4"), "{path}");
    // Attached, once the engine has probed it.
    let proxy = loop {
        let snap = client.snapshot();
        if let Some(v) = snap.assets[&asset].variants.iter().find(|v| v.kind == VariantKind::Proxy) {
            break v.clone();
        }
        assert!(std::time::Instant::now() < deadline, "the proxy was never attached");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!((proxy.width, proxy.height), (960, 540));
    let info = media_ffmpeg::Ffmpeg::new().probe(&Resolved { path: Some(path.clone().into()), guard: Box::new(()) }).unwrap();
    let v = info.video.unwrap();
    assert_eq!((v.width, v.height), (960, 540));
    assert!(["h264", "mpeg4"].contains(&v.codec.as_str()), "H.264, or MPEG-4 where no H.264 encoder exists: {}", v.codec);
    assert_eq!(v.rate, ve_time::Rate::FPS_25);
    let secs = info.duration.as_seconds_f64();
    assert!((secs - 2.0).abs() < 0.1, "as long as the original: {secs}");
}

/// The job queue with real exports: one at a time in order; held while the
/// editor plays and carried on after; a cancelled one leaves no file; and
/// when the queue is empty its thread is gone (race to idle).
#[test]
fn the_job_queue_runs_holds_and_cancels_exports() {
    let Some(src) = clip() else { return eprintln!("skipped: no ffmpeg CLI") };
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    let gpu = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("jobs");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let asset = e.import(src.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let a = snap.assets[&asset].clone();
    let c = make_clip(e.plugins(), &seq.format, &a, TrackKind::Video, Time::from_seconds(2), None);
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, Arc::new(c))]).unwrap()).unwrap();
    let client = e.spawn(Arc::new(|| {}));
    let out = |n: &str| MediaRef(format!("file:{}", dir.join(n).display()));
    // Queued before the GPU is ready: they wait.
    let first = client.queue_export(ExportPreset::ProResMov, out("first.mov"));
    let second = client.queue_export(ExportPreset::ProResMov, out("second.mov"));
    let third = client.queue_export(ExportPreset::ProResMov, out("third.mov"));
    let state = |id| client.jobs().list().into_iter().find(|j| j.id == id).unwrap().state;
    assert_eq!(state(first), JobState::Queued);
    // The editor is playing when the GPU arrives: the first starts, held.
    // (The engine's transport tells the queue; nothing else has to.)
    client.play(1.0);
    client.jobs().cancel(third);
    client.enable_jobs(gpu, None);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while state(first) != JobState::Held {
        assert!(std::time::Instant::now() < deadline, "the first export never started: {:?}", state(first));
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(state(first), JobState::Held, "held while playing");
    assert_eq!(state(second), JobState::Queued, "one at a time");
    assert_eq!(client.jobs().list().iter().find(|j| j.id == first).unwrap().progress, 0.0, "held before its first frame");
    client.stop();
    wait_idle(client.jobs());
    assert_eq!((state(first), state(second), state(third)), (JobState::Done, JobState::Done, JobState::Cancelled));
    assert!(dir.join("first.mov").exists() && dir.join("second.mov").exists());
    assert!(!dir.join("third.mov").exists(), "a job cancelled before it ran made nothing");
    // Nothing left: the runner thread has ended.
    assert!(!client.jobs().active());
    client.jobs().clear_finished();
    assert!(client.jobs().list().is_empty());
}

/// An engine with a 2 s clip on the timeline, for the job queue tests below.
fn queue_setup(dir_name: &str) -> Option<(EngineClient, PathBuf, (wgpu::Device, wgpu::Queue))> {
    let src = clip()?;
    if std::env::var_os("VE_NO_GPU").is_some() {
        return None;
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })).ok()?;
    let gpu = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(dir_name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let asset = e.import(src.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let a = snap.assets[&asset].clone();
    let c = make_clip(e.plugins(), &seq.format, &a, TrackKind::Video, Time::from_seconds(2), None);
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, Arc::new(c))]).unwrap()).unwrap();
    Some((e.spawn(Arc::new(|| {})), dir, gpu))
}

/// Pausing a job part-way gives the next one its turn; resumed, it waits
/// for its turn and carries on from where it stopped, and its file is whole.
/// `wait_idle` returns once only paused jobs are left.
#[test]
fn a_paused_job_yields_and_resumes_where_it_stopped() {
    let Some((client, dir, gpu)) = queue_setup("jobs_pause") else { return eprintln!("skipped: no ffmpeg CLI or GPU") };
    let out = |n: &str| MediaRef(format!("file:{}", dir.join(n).display()));
    let state = |id| client.jobs().list().into_iter().find(|j| j.id == id).unwrap();
    // Playing: the first starts held, before its first frame.
    client.play(1.0);
    let a = client.queue_export(ExportPreset::ProResMov, out("a.mov"));
    let b = client.queue_export(ExportPreset::ProResMov, out("b.mov"));
    client.enable_jobs(gpu, None);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while state(a).state != JobState::Held {
        assert!(std::time::Instant::now() < deadline, "the first export never started: {:?}", state(a).state);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Paused: the second takes its turn and finishes.
    client.jobs().pause(a, true);
    client.stop();
    wait_idle(client.jobs());
    assert_eq!(state(a).state, JobState::Paused);
    assert_eq!(state(b).state, JobState::Done, "the queue went on past the paused job");
    assert_eq!(state(a).progress, 0.0, "paused before its first frame, it made none");
    // Resumed: it finishes, as long as the other.
    client.jobs().pause(a, false);
    wait_idle(client.jobs());
    assert_eq!(state(a).state, JobState::Done);
    let probe = |n: &str| {
        use ve_ports::MediaBackend;
        let r = ve_ports::Resolved { path: Some(dir.join(n)), guard: Box::new(()) };
        media_ffmpeg::Ffmpeg::new().probe(&r).unwrap().duration.as_seconds_f64()
    };
    assert!((probe("a.mov") - probe("b.mov")).abs() < 0.05, "a: {} s, b: {} s", probe("a.mov"), probe("b.mov"));
    assert!(state(a).ran.is_some() && !client.jobs().active());
}

/// Cancelled the moment it starts: never Done, and nothing left on disk
/// (it was once marked Cancelled and then overwritten by Done when the
/// export, started anyway, finished).
#[test]
fn a_job_cancelled_as_it_starts_makes_nothing() {
    let Some((client, dir, gpu)) = queue_setup("jobs_cancel") else { return eprintln!("skipped: no ffmpeg CLI or GPU") };
    client.enable_jobs(gpu, None);
    for n in 0..5 {
        let name = format!("c{n}.mov");
        let id = client.queue_export(ExportPreset::ProResMov, MediaRef(format!("file:{}", dir.join(&name).display())));
        client.jobs().cancel(id);
        wait_idle(client.jobs());
        let s = client.jobs().list().into_iter().find(|j| j.id == id).unwrap().state;
        assert_eq!(s, JobState::Cancelled);
        assert!(!dir.join(&name).exists(), "a cancelled export left {name}");
    }
}

/// The app sent to the background again and again during an export
/// (iPadOS): each time it stops at a frame, off the GPU and out of the
/// encoder, makes no progress until the app is back, and the finished file
/// has every frame, in time, looking as if nothing had happened.
#[test]
fn an_export_survives_the_background() {
    use ve_ports::{MediaBackend, Resolved};
    let Some((client, dir, gpu)) = queue_setup("jobs_away") else { return eprintln!("skipped: no ffmpeg CLI or GPU") };
    let out = |n: &str| MediaRef(format!("file:{}", dir.join(n).display()));
    let job = |id| client.jobs().list().into_iter().find(|j| j.id == id).unwrap();
    client.enable_jobs(gpu, None);
    // A hardware encoder where there is one: that is what the OS takes away.
    let mut preset = ExportPreset::H264Mp4;
    let mut whole = client.queue_export(preset, out("whole.mp4"));
    wait_idle(client.jobs());
    if let JobState::Failed(why) = job(whole).state {
        eprintln!("ProRes instead: {why}");
        preset = ExportPreset::ProResProxy;
        whole = client.queue_export(preset, out("whole.mp4"));
        wait_idle(client.jobs());
    }
    assert_eq!(job(whole).state, JobState::Done);

    let cut = client.queue_export(preset, out("cut.mp4"));
    let mut stops = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !job(cut).state.finished() {
        assert!(std::time::Instant::now() < deadline, "stuck at {:?}", job(cut));
        client.backgrounded();
        assert!(client.jobs().wait_parked(std::time::Instant::now() + Duration::from_secs(20)));
        let at = job(cut);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(job(cut).progress, at.progress, "nothing is done in the background");
        if at.progress > 0.0 && at.progress < 1.0 {
            stops += 1;
        }
        client.foregrounded();
        std::thread::sleep(Duration::from_millis(40));
    }
    assert_eq!(job(cut).state, JobState::Done);
    assert!(stops >= 2, "stopped part-way {stops} times");

    let frames = |n: &str| {
        let mut d = media_ffmpeg::Ffmpeg::new().open_video(&Resolved { path: Some(dir.join(n)), guard: Box::new(()) }).unwrap();
        let mut v = Vec::new();
        while let Some(f) = d.next_frame().unwrap() {
            let ve_ports::CpuPlanes { planes, strides } = f.data.cpu().unwrap();
            // Every 40th line's luma bytes (the high one of 10-bit pairs).
            let deep = f.format != ve_ports::PixelFormat::Nv12 && f.format != ve_ports::PixelFormat::Yuv420p;
            let (skip, step, w) = if deep { (1, 2, f.width as usize * 2) } else { (0, 1, f.width as usize) };
            let luma: Vec<u8> = (0..f.height as usize).step_by(40).flat_map(|y| planes[0][y * strides[0]..][..w].iter().skip(skip).step_by(step * 7).copied().collect::<Vec<_>>()).collect();
            v.push((f.pts, luma));
        }
        v
    };
    let (a, b) = (frames("whole.mp4"), frames("cut.mp4"));
    assert_eq!(a.iter().map(|f| f.0).collect::<Vec<_>>(), b.iter().map(|f| f.0).collect::<Vec<_>>(), "every frame, at its time");
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        let diff = x.1.iter().zip(&y.1).map(|(p, q)| p.abs_diff(*q) as f64).sum::<f64>() / x.1.len() as f64;
        assert!(diff < 3.0, "frame {i} differs by {diff:.1} levels");
    }
}

/// Captions burnt into an export, or in files beside it: the picture has
/// them or is clean, the files are timed from the export's start, and no
/// file of the user's is written over.
#[test]
fn captions_burn_in_or_go_beside() {
    use ve_engine::{caption_edit, captions::Cue, CaptionFormat, ExportCaptions};
    use ve_ports::{MediaBackend, Resolved};
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    let gpu = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("captions-export");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("clean.en.srt"), "the user's own").unwrap();

    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let s = Time::from_seconds_f64;
    // Ten seconds of black, of which 1 s to 1.5 s is exported.
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let mut matte = ve_engine::make_generator_clip(e.plugins(), &seq.format, &ve_engine::intrinsic::plugin_ref(ve_engine::intrinsic::COLOR_MATTE), s(10.0)).unwrap();
    let fx = Arc::make_mut(matte.effects.iter_mut().next().unwrap());
    fx.params.insert("color".into(), Param::Constant(Value::Color([0.0, 0.0, 0.0, 1.0])));
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, Arc::new(matte))]).unwrap()).unwrap();
    e.execute(ve_engine::Command::SetMarks { owner: ve_engine::MarksOwner::Sequence(seq.id), marks: Marks { in_point: Some(s(1.0)), out_point: Some(s(1.5)), ..Default::default() } }).unwrap();
    let cue = |a: f64, b: f64, text: &str| Cue { range: ve_time::TimeRange::from_bounds(s(a), s(b)), text: text.into(), place: None };
    let settings = CaptionSettings { language: "en".into(), ..Default::default() };
    let (_, add) = caption_edit::add_track(&e.snapshot(), seq.id, settings, &[cue(0.5, 1.25, "MMMM MMMM MMMM"), cue(1.25, 4.0, "Later")]).unwrap();
    e.execute(add).unwrap();

    let client = e.spawn(Arc::new(|| {}));
    client.enable_jobs(gpu, None);
    let out = |n: &str| MediaRef(format!("file:{}", dir.join(n).display()));
    let burnt = client.queue_export(ExportPreset::ProResMov, out("burnt.mov"));
    let clean = client.queue_export_with(ExportPreset::ProResMov, Default::default(), out("clean.mov"), ExportCaptions::File(CaptionFormat::Srt));
    wait_idle(client.jobs());
    let job = |id| client.jobs().list().into_iter().find(|j| j.id == id).unwrap();
    assert_eq!((job(burnt).state, job(clean).state), (JobState::Done, JobState::Done));
    assert_eq!(job(clean).detail, "with clean.2.en.srt");
    assert_eq!(std::fs::read_to_string(dir.join("clean.en.srt")).unwrap(), "the user's own");
    assert_eq!(
        std::fs::read_to_string(dir.join("clean.2.en.srt")).unwrap(),
        "1\n00:00:00,000 --> 00:00:00,250\nMMMM MMMM MMMM\n\n2\n00:00:00,250 --> 00:00:00,500\nLater\n\n"
    );
    assert!(!dir.join("burnt.en.srt").exists());

    // White text low in the middle of the first frame, or none anywhere.
    let ff = media_ffmpeg::Ffmpeg::new();
    let bright = |name: &str| {
        let r = Resolved { path: Some(dir.join(name)), guard: Box::new(()) };
        let mut d = ff.open_video(&r).unwrap();
        let f = d.next_frame().unwrap().unwrap();
        let (w, h) = (f.width as usize, f.height as usize);
        let ve_ports::CpuPlanes { planes, strides } = f.data.cpu().unwrap();
        // 10-bit luma, as either end of 16 bits holds it.
        let wide = strides[0] >= w * 2;
        let luma = |x: usize, y: usize| if wide { u16::from_le_bytes([planes[0][y * strides[0] + x * 2], planes[0][y * strides[0] + x * 2 + 1]]) as u32 } else { planes[0][y * strides[0] + x] as u32 };
        let black = luma(4, 4);
        let lit = |y0: usize, y1: usize| (y0..y1).step_by(2).map(|y| (0..w).step_by(2).filter(|x| luma(*x, y) > black * 4).count()).sum::<usize>();
        (lit(0, h * 3 / 4), lit(h * 3 / 4, h))
    };
    let (above, below) = bright("burnt.mov");
    assert!(above == 0 && below > 500, "burnt in at the foot: {above}, {below}");
    assert_eq!(bright("clean.mov"), (0, 0), "a clean picture");
}

/// A LUT from a file to the pixels: an identity leaves colours alone, a
/// swap of red and blue swaps them, a curve inverts, and the amount mixes —
/// in either working space.
#[test]
fn luts_do_what_their_files_say() {
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("luts");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cube = |name: &str, f: fn([f32; 3]) -> [f32; 3]| {
        let mut s = String::from("TITLE \"made for a test\"\nLUT_3D_SIZE 17\n");
        for i in 0..17usize.pow(3) {
            let [r, g, b] = f([i % 17, i / 17 % 17, i / 289].map(|k| k as f32 / 16.0));
            s.push_str(&format!("{r:.6} {g:.6} {b:.6}\n"));
        }
        std::fs::write(dir.join(name), s).unwrap();
    };
    cube("Same.cube", |c| c);
    cube("Swap.CUBE", |[r, g, b]| [b, g, r]);
    std::fs::write(dir.join("Flip.cube"), "LUT_1D_SIZE 2\n1 1 1\n0 0 0\n").unwrap();
    std::fs::write(dir.join("Bad.cube"), "LUT_3D_SIZE 2\n0 0 0\n").unwrap();

    for space in ["ACEScg", "Linear Rec.709"] {
        let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
        e.new_project("t");
        for f in ["Same.cube", "Swap.CUBE", "Flip.cube"] {
            e.import_any(dir.join(f).to_str().unwrap()).unwrap();
        }
        let why = e.import_any(dir.join("Bad.cube").to_str().unwrap()).unwrap_err().to_string();
        assert_eq!(why, "Bad.cube: it says it has 8 colours but has 1");
        assert_eq!(**e.luts(), ["Flip", "Same", "Swap"].map(String::from));
        let snap = e.snapshot();
        let mut seq = (**snap.active().unwrap()).clone();
        seq.format.working_space = space.into();
        let mut matte = ve_engine::make_generator_clip(e.plugins(), &seq.format, &ve_engine::intrinsic::plugin_ref(ve_engine::intrinsic::COLOR_MATTE), Time::from_seconds(5)).unwrap();
        let fx = Arc::make_mut(matte.effects.iter_mut().next().unwrap());
        fx.params.insert("color".into(), Param::Constant(Value::Color([0.8, 0.5, 0.2, 1.0])));
        let clip = matte.id;
        Arc::make_mut(&mut seq.tracks[0]).clips.push_back(Arc::new(matte));
        let id = seq.id;
        e.execute(ve_engine::Command::Batch { label: String::new(), commands: vec![
            ve_engine::Command::RemoveSequence { sequence: id },
            ve_engine::Command::AddSequence { sequence: Arc::new(seq) },
            ve_engine::Command::SetActiveSequence { sequence: Some(id) },
        ] }).unwrap();
        let mut comp = Compositor::new(&device);
        let mut shot = |e: &Engine| {
            let snap = e.snapshot();
            let plan = ve_render::evaluate(snap.active().unwrap(), Time::ZERO, Quality::FULL);
            let f = ve_engine::frame::resolve(&snap, plan, e.plugins(), e.video(), None);
            comp.render(&device, &queue, &f.plan, &f.layers, f.seq_size, f.space);
            assert!(comp.errors.is_empty(), "{:?}", comp.errors);
            let (w, h, px) = comp.read_output(&device, &queue).unwrap();
            let i = ((h / 2 * w + w / 2) * 4) as usize;
            [px[i], px[i + 1], px[i + 2]]
        };
        let near = |p: [u8; 3], want: [f32; 3]| assert!((0..3).all(|k| (p[k] as f32 - want[k] * 255.0).abs() <= 1.6), "{space}: {p:?}, wanted {want:?}");
        near(shot(&e), [0.8, 0.5, 0.2]);
        e.set_clip_lut(clip, Some("Same")).unwrap();
        near(shot(&e), [0.8, 0.5, 0.2]);
        e.set_clip_lut(clip, Some("Swap")).unwrap();
        near(shot(&e), [0.2, 0.5, 0.8]);
        e.set_clip_lut(clip, Some("Flip")).unwrap();
        near(shot(&e), [0.2, 0.5, 0.8]);
        let snap = e.snapshot();
        let lut = snap.find_clip(clip).unwrap().2.effects.iter().find(|e| e.plugin.id == ve_engine::intrinsic::LUT).unwrap().clone();
        assert_eq!(snap.luts.len(), 3, "each one tried is in the project");
        e.execute(ve_engine::Command::SetEffectParam { clip, effect: lut.id, param: "intensity".into(), value: Some(Param::Constant(Value::Float(0.0))) }).unwrap();
        near(shot(&e), [0.8, 0.5, 0.2]);
        e.undo();

        // Saved with the one in use, and shown on a machine without the file.
        let file = MediaRef(format!("file:{}", dir.join("p.veproj").display()));
        e.save_as(file.clone()).unwrap();
        let mut other = Engine::new(platform_headless::platform(dir.join("elsewhere"), Arc::new(media_ffmpeg::Ffmpeg::new())));
        other.open(file).unwrap();
        assert!(other.luts().is_empty());
        assert_eq!(other.snapshot().luts.values().map(|l| l.name.clone()).collect::<Vec<_>>(), ["Flip"]);
        near(shot(&other), [0.2, 0.5, 0.8]);
        e.set_clip_lut(clip, None).unwrap();
        near(shot(&e), [0.8, 0.5, 0.2]);
        e.undo();
        near(shot(&e), [0.2, 0.5, 0.8]);
    }
}

/// A mask follows a moving, turning picture through a real file — either
/// way, from the middle — as one undoable edit; and the same on an
/// adjustment layer and a nested sequence, where the picture is rendered.
#[test]
fn masks_follow_what_they_cover() {
    // A small picture that crosses a plain one in two seconds, turning a
    // quarter meanwhile.
    let scene = "testsrc2=size=100x100:rate=25,loop=loop=-1:size=1,setpts=round(N/25/TB),format=rgba,rotate=PI/4*t:c=black@0:ow=142:oh=142[o];\
                 gradients=size=640x360:rate=25:duration=2:c0=0x305040:c1=0x604030:speed=0.00001[b];[b][o]overlay=x=60+100*t:y=60+50*t:eval=frame";
    let Some(file) = generated("track_src.mov", &["-f", "lavfi", "-i", scene, "-t", "2", "-c:v", "mpeg4", "-q:v", "2", "-pix_fmt", "yuv420p"]) else { return eprintln!("skipped: no ffmpeg CLI") };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("track");
    let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new())));
    e.new_project("t");
    let asset = e.import(file.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let two = Time::from_seconds(2);
    // Where the small picture's middle is, `t` seconds in.
    let truth = |t: f64| [60.0 + 71.0 + 100.0 * t, 60.0 + 71.0 + 50.0 * t];
    let masked = |mut c: Clip, t: f64, k: f64| {
        let m = Mask::new("m", MaskShape::Ellipse);
        let fx = Arc::make_mut(c.effects.iter_mut().find(|e| e.plugin.id == intrinsic::OPACITY).unwrap());
        for (n, v) in [("center", truth(t)), ("size", [110.0; 2])] {
            fx.params.insert(m.param(n), Param::Constant(Value::Vec2(v.map(|v| v * k))));
        }
        fx.masks.push_back(Arc::new(m.clone()));
        let fx = fx.id;
        (Arc::new(c), fx, m)
    };
    let (clip, fx, mask) = masked(make_clip(e.plugins(), &seq.format, &snap.assets[&asset], TrackKind::Video, two, None), 1.0, 1.0);
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, clip.clone())]).unwrap()).unwrap();
    let client = e.spawn(Arc::new(|| {}));
    let over = |client: &EngineClient| {
        let since = std::time::Instant::now();
        loop {
            if let Some(r) = client.tracked() {
                return r;
            }
            assert!(since.elapsed() < Duration::from_secs(90), "tracking stalled at {:?}", client.tracking().map(|t| t.progress()));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let until = |f: &dyn Fn() -> bool| {
        let since = std::time::Instant::now();
        while !f() {
            assert!(since.elapsed() < Duration::from_secs(5), "{:?}", client.drain_events());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let place = |client: &EngineClient, clip: ClipId, fx: EffectId, m: &Mask, t: f64| {
        let snap = client.snapshot();
        let c = snap.find_clip(clip).unwrap().2.clone();
        let e = c.effects.iter().find(|e| e.id == fx).unwrap().clone();
        m.place(|k| e.params.get(k).map(|p| p.value_at(Time::from_seconds_f64(t))))
    };
    let track = |clip: ClipId, effect, mask: &Mask, backwards| TrackRequest { clip, effect, mask: mask.id, from: Time::from_seconds(1), backwards, method: TrackMethod::All };
    let (half, end) = (Time::from_seconds(1).to_frame(seq.format.rate) + 1, two.to_frame(seq.format.rate));
    // On every frame the sequence shows, to within a pixel and a degree of
    // what the file shows then.
    let rate = seq.format.rate;
    let check = |client: &EngineClient, clip: ClipId, fx, m: &Mask, frames: std::ops::Range<i64>, k: f64| {
        for i in frames {
            let at = rate.frame_to_time(i);
            let t = ((at.as_seconds_f64() * 25.0 + 1e-6).floor() / 25.0).min(49.0 / 25.0);
            let (p, w) = (place(client, clip, fx, m, at.as_seconds_f64()), truth(t));
            let off = (p.center[0] - w[0] * k).hypot(p.center[1] - w[1] * k) / k;
            assert!(off < 1.0, "frame {i}: {off:.2} px off: {p:?}");
            assert!((p.rotation - 45.0 * (t - 1.0)).abs() < 1.0, "frame {i}: {p:?}");
            assert!((p.size[0] / k / 110.0 - 1.0).abs() < 0.02, "frame {i}: {p:?}");
        }
    };
    client.track_mask(track(clip.id, fx, &mask, false)).unwrap();
    assert!(client.track_mask(track(clip.id, fx, &mask, true)).is_err(), "one at a time");
    assert_eq!(over(&client).1, TrackEnd::Done);
    check(&client, clip.id, fx, &mask, half..end, 1.0);
    assert_eq!(place(&client, clip.id, fx, &mask, 0.0).center, truth(1.0), "nothing before");
    client.track_mask(track(clip.id, fx, &mask, true)).unwrap();
    assert_eq!(over(&client).1, TrackEnd::Done);
    check(&client, clip.id, fx, &mask, 0..end, 1.0);
    // One undo each.
    assert_eq!(client.published().undo_label.as_deref(), Some("Track Mask"));
    client.undo();
    client.undo();
    until(&|| place(&client, clip.id, fx, &mask, 1.8).center == truth(1.0));
    // Leaving the app ends it, and what it had found by then is kept.
    client.track_mask(track(clip.id, fx, &mask, false)).unwrap();
    until(&|| client.tracking().is_none_or(|t| t.progress() > 0.1));
    client.backgrounded();
    let (_, how, last) = over(&client);
    assert!(matches!(how, TrackEnd::Stopped | TrackEnd::Done) && last.is_some_and(|t| t > Time::from_seconds(1)), "{how:?} {last:?}");
    client.foregrounded();
    check(&client, clip.id, fx, &mask, half..last.unwrap().to_frame(rate) + 1, 1.0);
    // Nothing to hold on to in the plain background.
    let mut plain = (*clip).clone();
    let f = Arc::make_mut(plain.effects.iter_mut().find(|e| e.id == fx).unwrap());
    f.params.insert(mask.param("center"), Param::Constant(Value::Vec2([560.0, 60.0])));
    client.execute(ve_engine::Command::SetClip { clip: Arc::new(plain) });
    until(&|| place(&client, clip.id, fx, &mask, 1.0).center == [560.0, 60.0]);
    client.track_mask(track(clip.id, fx, &mask, false)).unwrap();
    assert!(matches!(over(&client).1, TrackEnd::Failed(why) if why.contains("too little detail")));

    // Rendered: an adjustment layer over it, in the sequence's pixels (the
    // clip fills it: ×3).
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    client.enable_jobs(pollster::block_on(adapter.request_device(&Default::default())).unwrap(), None);
    let snap = client.snapshot();
    let plugins = client.plugins();
    let (layer, fx, mask) = masked(make_generator_clip(&plugins, &seq.format, &intrinsic::plugin_ref(intrinsic::ADJUSTMENT), two).unwrap(), 1.0, 3.0);
    let upper = seq.tracks.iter().filter(|t| t.kind == TrackKind::Video).nth(1).unwrap().id;
    client.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(upper, layer.clone())]).unwrap());
    until(&|| client.snapshot().find_clip(layer.id).is_some());
    // (Undone above, the clip under it has its mask in the wrong place: off.)
    let mut under = (*client.snapshot().find_clip(clip.id).unwrap().2.clone()).clone();
    Arc::make_mut(under.effects.iter_mut().find(|e| !e.masks.is_empty()).unwrap()).masks.clear();
    client.execute(ve_engine::Command::SetClip { clip: Arc::new(under) });
    until(&|| client.snapshot().find_clip(clip.id).unwrap().2.effects.iter().all(|e| e.masks.is_empty()));
    client.track_mask(track(layer.id, fx, &mask, false)).unwrap();
    assert_eq!(over(&client).1, TrackEnd::Done);
    check(&client, layer.id, fx, &mask, half..end, 3.0);

    // And all of it nested, followed as one clip.
    let make = |s: &Sequence, k, l| {
        let c = make_sequence_clip(&plugins, &seq.format, s, k, l);
        if k == TrackKind::Video { (*masked(c, 1.0, 3.0).0).clone() } else { c }
    };
    client.execute(edit::nest(&client.snapshot(), seq.id, &[clip.id, layer.id], "Nest", make).unwrap());
    until(&|| client.snapshot().find_clip(layer.id).is_none());
    let snap = client.snapshot();
    let nest = snap.active().unwrap().tracks.iter().flat_map(|t| t.clips.iter()).find(|c| c.effects.iter().any(|e| !e.masks.is_empty())).unwrap().clone();
    let fx = nest.effects.iter().find(|e| !e.masks.is_empty()).unwrap();
    client.track_mask(track(nest.id, fx.id, &fx.masks[0], true)).unwrap();
    assert_eq!(over(&client).1, TrackEnd::Done);
    check(&client, nest.id, fx.id, &fx.masks[0], 0..half, 3.0);
}

/// A shaken shot is held still, its edges hidden; made small, it moves within
/// its own frame. Cutting it and saving it change nothing.
#[test]
fn stabilizing_holds_a_shaken_shot() {
    // Seen through a window that jumps about over a still picture.
    let scene = "testsrc2=size=800x480:rate=25,loop=loop=-1:size=1,setpts=round(N/25/TB),crop=640:360:x=80+2*floor(12*sin(n*0.9)):y=60+2*floor(9*sin(n*1.37+1))";
    let Some(file) = generated("shaken.mov", &["-f", "lavfi", "-i", scene, "-t", "2", "-c:v", "mpeg4", "-q:v", "2", "-pix_fmt", "yuv420p"]) else { return eprintln!("skipped: no ffmpeg CLI") };
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("steady");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let platform = || platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new()));
    let mut e = Engine::new(platform());
    e.new_project("t");
    let asset = e.import(file.to_str().unwrap()).unwrap();
    let snap = e.snapshot();
    let seq = snap.active().unwrap().clone();
    let clip = make_clip(e.plugins(), &seq.format, &snap.assets[&asset], TrackKind::Video, Time::from_seconds(2), None);
    let id = clip.id;
    e.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, Arc::new(clip))]).unwrap()).unwrap();
    let client = e.spawn(Arc::new(|| {}));
    let until = |f: &dyn Fn() -> bool| {
        let since = std::time::Instant::now();
        while !f() {
            assert!(since.elapsed() < Duration::from_secs(60), "{:?}", client.drain_events());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut comp = Compositor::new(&device);
    let mut shot = |p: &Snapshot, i: i64| {
        let seq = p.active().unwrap();
        let plan = ve_render::evaluate(seq, seq.format.rate.frame_to_time(i), Quality { scale: 0.25, use_proxies: false });
        let f = ve_engine::frame::resolve(p, plan, &client.plugins(), client.video(), Some(Duration::from_secs(20)));
        assert!(f.complete && f.missing.is_empty(), "{:?}", f.missing);
        comp.render(&device, &queue, &f.plan, &f.layers, f.seq_size, f.space);
        comp.read_output(&device, &queue).unwrap()
    };
    let differ = |a: &[u8], b: &[u8]| a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>() / a.len() as f64;
    let mut wobble = |p: &Snapshot| {
        let first = shot(p, 0).2;
        (1..46).step_by(4).map(|i| differ(&first, &shot(p, i).2)).fold(0.0, f64::max)
    };
    let shaken = wobble(&client.snapshot());
    let effect = Effect {
        id: EffectId::new(),
        plugin: intrinsic::plugin_ref(intrinsic::STABILIZE),
        enabled: true,
        params: [("result".to_string(), Param::Constant(Value::Choice(1))), ("max_zoom".to_string(), Param::Constant(Value::Float(200.0)))].into_iter().collect(),
        masks: Default::default(),
    };
    let fx = effect.id;
    client.execute(ve_engine::Command::AddEffect { clip: id, index: 2, effect: Arc::new(effect) });
    client.analyze(id, fx).unwrap();
    until(&|| client.analyses().is_empty() && client.snapshot().paths.len() == 1);
    let p = client.snapshot();
    let still = wobble(&p);
    assert!(shaken > 10.0 && still < shaken / 6.0, "{shaken:.1} → {still:.1}");
    let zoom = ve_render::steady_zoom(&p, p.find_clip(id).unwrap().2).unwrap();
    assert!((1.05..1.2).contains(&zoom), "{zoom}");
    assert_eq!(client.published().undo_label.as_deref(), Some("Stabilize"));

    // The same after a cut (both halves), and out of a file.
    client.execute(edit::razor(&p, &[id], Time::from_seconds(1), true).unwrap());
    until(&|| client.snapshot().active().unwrap().tracks[0].clips.len() == 2);
    let cut = client.snapshot();
    let mut at = |p: &Snapshot, i| shot(p, i).2;
    assert_eq!(at(&cut, 30), at(&p, 30));
    let to = MediaRef(format!("file:{}", dir.join("p.veproj").display()));
    client.save_as(to.clone());
    until(&|| !client.published().dirty);
    let mut other = Engine::new(platform());
    other.open(to).unwrap();
    assert_eq!(at(&other.snapshot(), 30), at(&p, 30));

    // Half size, its frame stands still, the picture filling all of it.
    let mut c = (**p.find_clip(id).unwrap().2).clone();
    let m = Arc::make_mut(c.effects.iter_mut().find(|e| e.plugin.id == intrinsic::MOTION).unwrap());
    let Some(Param::Constant(Value::Float(full))) = m.params.get("scale").cloned() else { panic!() };
    m.params.insert("scale".into(), Param::Constant(Value::Float(full / 2.0)));
    let mut small = (*p).clone();
    let mut s = (**small.active().unwrap()).clone();
    Arc::make_mut(&mut s.tracks[0]).clips[0] = Arc::new(c);
    small.sequences.insert(s.id, Arc::new(s));
    let small = Arc::new(small);
    for i in [3, 11, 20] {
        let (w, h, px) = shot(&small, i);
        for y in 0..h {
            for x in 0..w {
                let (inside, near) = ((w / 4..w * 3 / 4).contains(&x) && (h / 4..h * 3 / 4).contains(&y), |v: u32, e: u32| v.abs_diff(e) <= 1);
                if near(x, w / 4) || near(x, w * 3 / 4) || near(y, h / 4) || near(y, h * 3 / 4) {
                    continue;
                }
                let lit = px[((y * w + x) * 4) as usize..][..3].iter().any(|v| *v > 0);
                // (The scene has black in it: only the outside is certain.)
                assert!(inside || !lit, "frame {i}: something at {x}, {y}, outside its frame");
            }
        }
    }
}

/// A sequence of real files goes out in every format and comes back into
/// another project: the same cuts of the same files, by their timecode where
/// that is how the format counts. Files that moved are found beside the
/// timeline; missing ones are offline until one is linked.
#[test]
fn timelines_go_out_and_come_back() {
    let make = |name: &str, tc: &str, hz: &str| {
        let (v, a) = ("testsrc2=size=320x180:rate=25:duration=8", format!("sine=frequency={hz}:duration=8"));
        generated(name, &["-f", "lavfi", "-i", v, "-f", "lavfi", "-i", &a, "-c:v", "mpeg4", "-q:v", "4", "-c:a", "aac", "-timecode", tc, "-shortest"])
    };
    let (Some(one), Some(two)) = (make("tc_one.mov", "01:00:00:00", "300"), make("tc_two.mov", "10:20:30:05", "500")) else { return eprintln!("skipped: no ffmpeg CLI") };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("exchange");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("media")).unwrap();
    let copied: Vec<PathBuf> = [&one, &two].iter().map(|f| { let to = dir.join("media").join(f.file_name().unwrap()); std::fs::copy(f, &to).unwrap(); to }).collect();
    let ffmpeg = media_ffmpeg::Ffmpeg::new();
    let tc = |f: &PathBuf| ve_ports::MediaBackend::timecode(&ffmpeg, &ve_ports::Resolved { path: Some(f.clone()), guard: Box::new(()) });
    let at = |s: &str| ve_time::Timecode::parse(s, Rate::FPS_25);
    assert_eq!([tc(&one), tc(&two)], [at("01:00:00:00"), at("10:20:30:05")]);

    let platform = || platform_headless::platform(&dir, Arc::new(media_ffmpeg::Ffmpeg::new()));
    let mut e = Engine::new(platform());
    e.new_project("t");
    let assets: Vec<AssetId> = copied.iter().map(|f| e.import(f.to_str().unwrap()).unwrap()).collect();
    // One 1–3 s of the first, then 2–5 s of the second, a dissolve between;
    // at 25, as the media.
    let mut seq = (**e.snapshot().active().unwrap()).clone();
    seq.id = SequenceId::new();
    seq.name = "Cut".into();
    seq.format.rate = Rate::FPS_25;
    let id = seq.id;
    e.execute(ve_engine::Command::AddSequence { sequence: Arc::new(seq) }).unwrap();
    e.execute(ve_engine::Command::SetActiveSequence { sequence: Some(id) }).unwrap();
    let s = Time::from_seconds;
    for (a, from, len, to) in [(0, 1, 2, 0), (1, 2, 3, 2)] {
        let snap = e.snapshot();
        let seq = snap.active().unwrap();
        let (_, mut items) = clips_for_asset(e.plugins(), seq, &snap.assets[&assets[a]], s(len), None, None);
        items.iter_mut().for_each(|(_, c)| Arc::make_mut(c).source_range = ve_time::TimeRange::new(s(from), s(len)));
        e.execute(edit::overwrite(&snap, id, s(to), &items).unwrap()).unwrap();
    }
    let half = Time::from_seconds_f64(0.4);
    let second = e.snapshot().active().unwrap().tracks[0].clips[1].id;
    let t = Transition { id: EffectId::new(), plugin: intrinsic::plugin_ref(intrinsic::DISSOLVE), before: half, after: half, params: Default::default() };
    e.execute(edit::set_transition(&e.snapshot(), second, Edge::Start, Some(t)).unwrap()).unwrap();
    // (Something no other editor has.)
    let fx = Effect { id: EffectId::new(), plugin: intrinsic::plugin_ref(intrinsic::GRADE), enabled: true, params: Default::default(), masks: Default::default() };
    e.execute(ve_engine::Command::AddEffect { clip: second, index: 2, effect: Arc::new(fx) }).unwrap();

    type Row = (bool, String, f64, f64, f64, Option<(f64, f64)>);
    let rows = |p: &Snapshot| -> Vec<Row> {
        let q = p.active().unwrap();
        let r = |t: Time| (t.as_seconds_f64() * 100.0).round() / 100.0;
        let name = |c: &Clip| if let ClipSource::Asset { asset, .. } = &c.source { p.assets[asset].name.clone() } else { String::new() };
        q.tracks.iter().flat_map(|t| t.clips.iter().map(move |c| (t.kind == TrackKind::Audio, c))).map(|(a, c)| (a, name(c), r(c.timeline_start), r(c.source_range.duration), r(c.source_range.start), c.transition_in.as_ref().map(|t| (r(t.before), r(t.after))))).collect()
    };
    let want = rows(&e.snapshot());
    assert_eq!(want.len(), 4);
    let report = |e: &mut Engine| e.drain_events().into_iter().find_map(|x| if let Event::Report(r) = x { Some(r) } else { None }).expect("a report");
    e.drain_events();
    for f in TimelineFormat::ALL {
        let to = dir.join(format!("cut.{}", f.extension()));
        e.export_timeline(&MediaRef(format!("file:{}", to.display())), f).unwrap();
        assert!(report(&mut e).notes.iter().any(|n| n.contains("grades")), "{f:?}");
        let mut other = Engine::new(platform());
        other.new_project("other");
        // An EDL is read at the open sequence's rate: 25.
        let mut q = (**other.snapshot().active().unwrap()).clone();
        (q.id, q.format.rate) = (SequenceId::new(), Rate::FPS_25);
        let q_id = q.id;
        other.execute(ve_engine::Command::AddSequence { sequence: Arc::new(q) }).unwrap();
        other.execute(ve_engine::Command::SetActiveSequence { sequence: Some(q_id) }).unwrap();
        other.drain_events();
        other.import_any(to.to_str().unwrap()).unwrap();
        let r = report(&mut other);
        assert!(!r.summary.contains("not found"), "{f:?}: {}", r.summary);
        let mut got = rows(&other.snapshot());
        if f == TimelineFormat::Edl {
            // Its dissolve is all after the cut, which comes that much sooner.
            assert_eq!(got[..2], [(false, "tc_one.mov".into(), 0.0, 1.6, 1.0, None), (false, "tc_two.mov".into(), 1.6, 3.4, 1.6, Some((0.0, 0.8)))]);
            got.drain(..2);
            assert_eq!(got, want[2..]);
        } else {
            assert_eq!(got, want, "{f:?}");
        }
        assert_eq!(other.snapshot().assets.len(), 2, "{f:?}");
        assert_eq!(other.undo_label(), Some("Import Timeline"));
        let sequences = other.snapshot().sequences.len();
        assert!(other.undo() && other.snapshot().sequences.len() == sequences - 1 && other.snapshot().assets.is_empty());
    }

    // The folder moved, timelines and all: found beside them.
    let moved = dir.with_file_name("exchange moved");
    let _ = std::fs::remove_dir_all(&moved);
    std::fs::create_dir_all(&moved).unwrap();
    std::fs::rename(dir.join("media"), moved.join("media")).unwrap();
    std::fs::copy(dir.join("cut.fcpxml"), moved.join("cut.fcpxml")).unwrap();
    let mut other = Engine::new(platform());
    other.new_project("other");
    other.drain_events();
    other.import_any(moved.join("cut.fcpxml").to_str().unwrap()).unwrap();
    assert!(!report(&mut other).summary.contains("not found"));
    assert_eq!(rows(&other.snapshot()), want);
    // Without them: offline, but all there; linking one links the other.
    let mut other = Engine::new(platform());
    other.new_project("other");
    other.drain_events();
    other.import_any(dir.join("cut.xml").to_str().unwrap()).unwrap();
    let r = report(&mut other);
    assert!(r.summary.contains("2 files were not found: tc_one.mov, tc_two.mov"), "{}", r.summary);
    assert_eq!(rows(&other.snapshot()), want);
    let first = other.snapshot().assets.values().find(|a| a.name == "tc_one.mov").unwrap().id;
    other.relink(first, moved.join("media/tc_one.mov").to_str().unwrap()).unwrap();
    assert!(other.snapshot().assets.values().all(|a| a.media.0.contains("exchange moved")), "both");
    // Already in the bin, however it is called there now (an iPad's way).
    let mut other = Engine::new(platform());
    other.new_project("other");
    for f in [&one, &two] {
        other.import(f.to_str().unwrap()).unwrap();
    }
    other.drain_events();
    other.import_any(dir.join("cut.otio").to_str().unwrap()).unwrap();
    assert!(!report(&mut other).summary.contains("not found"));
    assert_eq!((rows(&other.snapshot()), other.snapshot().assets.len()), (want, 2));
    // A damaged one changes nothing.
    std::fs::write(dir.join("bad.xml"), "<xmeml><sequence>").unwrap();
    let before = other.snapshot();
    assert!(other.import_any(dir.join("bad.xml").to_str().unwrap()).unwrap_err().to_string().contains("damaged"));
    assert_eq!(before, other.snapshot());
}

/// HLG footage exported as HDR keeps its highlights, titles at normal white;
/// exported as ever, they roll off to white. H.264 says it cannot.
#[test]
fn hdr_footage_exports_as_hdr() {
    // Left to right: HLG 0.5, 0.75 (white) and 0.95 (a highlight).
    let bars = "color=gray:size=320x180:rate=25:duration=1,format=yuv422p10le,geq=lum='64+876*if(lt(X,107),0.5,if(lt(X,214),0.75,0.95))':cb=512:cr=512";
    let Some(src) = generated("hlg_bars.mov", &["-f", "lavfi", "-i", bars, "-vf", "setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc:range=tv", "-c:v", "prores_ks", "-profile:v", "3", "-color_primaries", "bt2020", "-color_trc", "arib-std-b67", "-colorspace", "bt2020nc"]) else { return eprintln!("skipped: no ffmpeg CLI") };
    let Some((client, dir, gpu)) = queue_setup("hdr") else { return eprintln!("skipped: no GPU") };
    client.import(vec![src.to_string_lossy().into_owned()]);
    let until = |f: &dyn Fn() -> bool| {
        let since = std::time::Instant::now();
        while !f() {
            assert!(since.elapsed() < Duration::from_secs(30), "{:?}", client.drain_events());
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    until(&|| client.snapshot().assets.len() == 2);
    let snap = client.snapshot();
    let a = snap.assets.values().find(|a| a.name == "hlg_bars.mov").unwrap().clone();
    let seq = snap.active().unwrap().clone();
    let c = make_clip(&client.plugins(), &seq.format, &a, TrackKind::Video, Time::from_seconds(1), None);
    client.execute(edit::overwrite(&snap, seq.id, Time::ZERO, &[(seq.tracks[0].id, Arc::new(c))]).unwrap());
    let marks = Marks { out_point: Some(Time::from_seconds_f64(0.2)), ..Default::default() };
    client.execute(ve_engine::Command::SetMarks { owner: MarksOwner::Sequence(seq.id), marks });
    until(&|| client.snapshot().active().unwrap().marks.out_point.is_some());
    client.enable_jobs(gpu, None);
    let out = |n: &str| MediaRef(format!("file:{}", dir.join(n).display()));
    let made: Vec<_> = ExportColor::ALL.iter().enumerate().map(|(i, c)| client.queue_export_with(ExportPreset::ProResMov, *c, out(&format!("{i}.mov")), ExportCaptions::Burn)).collect();
    let refused = client.queue_export_with(ExportPreset::H264Mp4, ExportColor::ALL[1], out("no.mp4"), ExportCaptions::Burn);
    wait_idle(client.jobs());
    let state = |id| client.jobs().list().into_iter().find(|j| j.id == id).unwrap().state;
    assert!(matches!(state(refused), JobState::Failed(why) if why.contains("cannot hold HDR")));
    assert!(!dir.join("no.mp4").exists());
    // The signal of each bar, 0 to 1.
    let bars = |i: usize| {
        assert_eq!(state(made[i]), JobState::Done);
        let file = ve_ports::Resolved { path: Some(dir.join(format!("{i}.mov"))), guard: Box::new(()) };
        let f = ve_ports::MediaBackend::open_video(&media_ffmpeg::Ffmpeg::new(), &file).unwrap().next_frame().unwrap().unwrap();
        let cpu = f.data.cpu().unwrap();
        let at = |x: usize| { let i = 540 * cpu.strides[0] + x * 2; ((u16::from_le_bytes([cpu.planes[0][i], cpu.planes[0][i + 1]]) >> 6) as f64 - 64.0) / 876.0 };
        (f.color.transfer.clone(), [320, 960, 1600].map(at))
    };
    let near = |got: [f64; 3], want: [f64; 3]| got.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.008);
    let (sdr, hlg, pq) = (bars(0), bars(1), bars(2));
    assert!(hlg.0 == "arib-std-b67" && near(hlg.1, [0.5, 0.75, 0.95]), "{hlg:?}");
    // 0.95 is 763 cd/m²: PQ 0.7235; and 0.5 is 50.7: PQ 0.4417.
    assert!(pq.0 == "smpte2084" && near(pq.1, [0.4417, 0.5807, 0.7235]), "{pq:?}");
    assert!(sdr.0 == "bt709" && sdr.1[1] > 0.95 && sdr.1[2] > 0.99, "{sdr:?}");
}
