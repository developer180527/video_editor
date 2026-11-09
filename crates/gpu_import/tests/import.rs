//! Hardware-decoded frames imported without a copy must look exactly like the
//! same frames decoded to memory. Needs the `ffmpeg` CLI, a GPU, and (for
//! anything to be imported) Apple's VideoToolbox; skips otherwise.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use media_ffmpeg::VideoDec;
use ve_ports::{FrameData, Resolved, VideoDecoder, VideoFrame};
use ve_render::*;
use ve_time::Time;

fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
    // CI runners whose software GPU crashes (Windows ARM64) skip GPU tests.
    if std::env::var_os("VE_NO_GPU").is_some() {
        return None;
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })).ok()?;
    // Which GPU the tests got (CI logs: a software adapter where there is no GPU).
    eprintln!("test GPU: {:?}", adapter.get_info());
    let features = adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_features: features, ..Default::default() })).ok()
}

fn clip(name: &str, args: &[&str]) -> Option<Resolved> {
    let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "smptebars=size=640x360:rate=25:duration=0.4"])
        .args(args)
        .arg(&p)
        .status()
        .is_ok_and(|s| s.success());
    ok.then(|| Resolved { path: Some(p), guard: Box::new(()) })
}

fn first(r: &Resolved, native: bool) -> Arc<VideoFrame> {
    let mut d = VideoDec::open_with(r, true, native).unwrap();
    Arc::new(d.next_frame().unwrap().unwrap())
}

fn render(dev: &(wgpu::Device, wgpu::Queue), frame: Arc<VideoFrame>, importer: Option<Arc<dyn TextureImporter>>) -> Vec<u8> {
    let (device, queue) = dev;
    let mut c = Compositor::new(device);
    c.set_importer(importer);
    let (w, h) = (frame.width, frame.height);
    let motion = Motion { position: [w as f32 / 2.0, h as f32 / 2.0], scale: 100.0, rotation: 0.0, anchor: [w as f32 / 2.0, h as f32 / 2.0], crop: [0.0; 4] };
    let layer = RenderLayer::of_frame(frame, motion, 1.0);
    let plan = FramePlan { time: Time::ZERO, width: w, height: h, layers: vec![], proxies: false };
    c.render(device, queue, &plan, &[layer], (w, h), WorkingSpace::AcesCg);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    c.read_output(device, queue).unwrap().2
}

fn check(name: &str, args: &[&str]) {
    let Some(r) = clip(name, args) else { return eprintln!("skipped: no ffmpeg CLI / encoder for {name}") };
    let Some(dev) = gpu() else { return eprintln!("skipped: no GPU") };
    let native = first(&r, true);
    if !matches!(native.data, FrameData::Native(_)) {
        return eprintln!("skipped: {name} was not hardware-decoded here");
    }
    // The importer really takes it (not the copy fallback, which also matches).
    let [luma, chroma] = gpu_import::importer().expect("an importer here").import(&dev.0, &native).expect("imported");
    let deep = native.format == ve_ports::PixelFormat::P010;
    assert_eq!((luma.format(), chroma.format()), if deep { (wgpu::TextureFormat::R16Unorm, wgpu::TextureFormat::Rg16Unorm) } else { (wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm) });
    assert_eq!((luma.width(), chroma.width()), (native.width, native.width / 2));
    let reference = render(&dev, first(&r, false), None);
    let imported = render(&dev, native.clone(), gpu_import::importer());
    let copied = render(&dev, native, None); // no importer: the copy fallback
    for (what, img) in [("imported", &imported), ("copied", &copied)] {
        let worst = img.iter().zip(&reference).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        assert!(worst <= 1, "{name}: {what} frame differs from memory decode by up to {worst}");
    }
}

#[test]
fn nv12_imports_like_memory() {
    check("import_h264.mp4", &["-c:v", "h264_videotoolbox", "-pix_fmt", "nv12"]);
}

#[test]
fn p010_imports_like_memory() {
    check("import_hevc10.mp4", &["-c:v", "hevc_videotoolbox", "-profile:v", "main10", "-pix_fmt", "p010le", "-tag:v", "hvc1"]);
}

fn moving(name: &str, args: &[&str]) -> Option<Resolved> {
    let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let ok = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25:duration=3"])
        .args(args)
        .arg(&p)
        .status()
        .is_ok_and(|s| s.success());
    ok.then(|| Resolved { path: Some(p), guard: Box::new(()) })
}

/// The importer keeps the textures it made for each of the decoder's
/// surfaces and hands them out again when the surface comes back with a
/// new frame. Every frame of a moving clip, through one compositor and one
/// importer, must still match the same frame decoded to memory — a stale
/// picture (last round's frame on a reused surface) would not.
fn check_reuse(name: &str, args: &[&str]) {
    let Some(r) = moving(name, args) else { return eprintln!("skipped: no ffmpeg CLI / encoder for {name}") };
    let Some(dev) = gpu() else { return eprintln!("skipped: no GPU") };
    let (device, queue) = &dev;
    let mut native = VideoDec::open_with(&r, true, true).unwrap();
    let mut memory = VideoDec::open_with(&r, true, false).unwrap();
    let importer = gpu_import::importer().expect("an importer here");
    let mut cached = Compositor::new(device);
    cached.set_importer(Some(importer.clone()));
    let mut plain = Compositor::new(device);
    let mut seen: Vec<wgpu::Texture> = Vec::new();
    let (mut frames, mut reused, mut previous) = (0, 0, None::<Vec<u8>>);
    let draw = |c: &mut Compositor, frame: Arc<VideoFrame>| {
        let (w, h) = (frame.width, frame.height);
        let motion = Motion { position: [w as f32 / 2.0, h as f32 / 2.0], scale: 100.0, rotation: 0.0, anchor: [w as f32 / 2.0, h as f32 / 2.0], crop: [0.0; 4] };
        let plan = FramePlan { time: Time::ZERO, width: w, height: h, layers: vec![], proxies: false };
        c.render(device, queue, &plan, &[RenderLayer::of_frame(frame, motion, 1.0)], (w, h), WorkingSpace::AcesCg);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        c.read_output(device, queue).unwrap().2
    };
    while let (Some(n), Some(m)) = (native.next_frame().unwrap(), memory.next_frame().unwrap()) {
        if !matches!(n.data, FrameData::Native(_)) {
            return eprintln!("skipped: {name} was not hardware-decoded here");
        }
        let n = Arc::new(n);
        let [luma, _] = importer.import(device, &n).expect("imported");
        if seen.contains(&luma) {
            reused += 1;
        } else {
            seen.push(luma);
        }
        let got = draw(&mut cached, n);
        let want = draw(&mut plain, Arc::new(m));
        let worst = got.iter().zip(&want).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        assert!(worst <= 1, "{name}: frame {frames} differs from memory decode by up to {worst}");
        if let Some(p) = &previous {
            assert!(p != &want, "{name}: frame {frames} is the same picture as the one before; the test needs motion");
        }
        previous = Some(want);
        frames += 1;
    }
    assert!(frames >= 70, "{name}: only {frames} frames");
    assert!(reused > frames / 2, "{name}: surfaces reused for only {reused} of {frames} frames ({} surfaces)", seen.len());
    eprintln!("{name}: {frames} frames, {} surfaces, {reused} reused", seen.len());
}

#[test]
fn nv12_surfaces_reused_show_each_new_frame() {
    check_reuse("reuse_h264.mp4", &["-c:v", "h264_videotoolbox", "-pix_fmt", "nv12"]);
}

#[test]
fn p010_surfaces_reused_show_each_new_frame() {
    check_reuse("reuse_hevc10.mp4", &["-c:v", "hevc_videotoolbox", "-profile:v", "main10", "-pix_fmt", "p010le", "-tag:v", "hvc1"]);
}
