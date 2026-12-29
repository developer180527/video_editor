//! The compositor on a real GPU, headless. Skips when no adapter exists (CI
//! without a GPU).

use std::sync::Arc;
use ve_ports::{ColorTags, FrameData, PixelFormat, VideoFrame};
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
    let desc = wgpu::DeviceDescriptor { required_features: features, ..Default::default() };
    pollster::block_on(adapter.request_device(&desc)).ok()
}

/// A flat NV12 frame: limited-range luma `y`, neutral chroma.
fn gray(w: u32, h: u32, y: u8) -> Arc<VideoFrame> {
    Arc::new(VideoFrame {
        pts: Time::ZERO,
        duration: Time::from_seconds(1),
        width: w,
        height: h,
        format: PixelFormat::Nv12,
        color: ColorTags { primaries: "bt709".into(), transfer: "bt709".into(), matrix: "bt709".into(), full_range: false },
        data: FrameData::Cpu { planes: vec![vec![y; (w * h) as usize], vec![128; (w * h / 2) as usize]], strides: vec![w as usize, w as usize] },
    })
}

fn plan(w: u32, h: u32) -> FramePlan {
    FramePlan { time: Time::ZERO, width: w, height: h, layers: vec![], proxies: false }
}

fn layer(frame: Arc<VideoFrame>, scale: f32, opacity: f32) -> RenderLayer {
    let (w, h) = (frame.width as f32, frame.height as f32);
    RenderLayer::of_frame(frame, Motion { position: [32.0, 18.0], scale, rotation: 0.0, anchor: [w / 2.0, h / 2.0], crop: [0.0; 4] }, opacity)
}

fn px(img: &(u32, u32, Vec<u8>), x: u32, y: u32) -> [u8; 4] {
    let i = ((y * img.0 + x) * 4) as usize;
    [img.2[i], img.2[i + 1], img.2[i + 2], img.2[i + 3]]
}

fn render(layers: &[RenderLayer], space: WorkingSpace) -> Option<(u32, u32, Vec<u8>)> {
    let (device, queue) = gpu()?;
    let mut c = Compositor::new(&device);
    c.render(&device, &queue, &plan(64, 36), layers, (64, 36), space);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    c.read_output(&device, &queue)
}

#[test]
fn rec709_round_trips_through_acescg() {
    let Some(img) = render(&[layer(gray(64, 36, 126), 100.0, 1.0)], WorkingSpace::AcesCg) else {
        return eprintln!("skipped: no GPU");
    };
    // Luma 126 (limited) is 0.502 encoded; it must come back as 128 ± 1 —
    // and grey: chroma 128 is exactly neutral (a 0.5 midpoint tinted it).
    let p = px(&img, 32, 18);
    assert!((127..=129).contains(&p[1]), "{p:?}");
    assert!(p[0] == p[1] && p[1] == p[2], "neutral grey picked up a tint: {p:?}");
}

/// The texture values of 10-bit limited-range levels: P010 keeps them in
/// the top bits of 16, so they read as v·64/65535.
#[test]
fn levels_are_exact() {
    let read10 = |v: u32| (v * 64) as f32 / 65535.0;
    let (yo, ys, cs, cm) = yuv_levels(true, false);
    assert!(((read10(64) - yo) * ys).abs() < 1e-6, "10-bit black");
    assert!(((read10(940) - yo) * ys - 1.0).abs() < 1e-6, "10-bit white");
    assert!((read10(512) - cm).abs() < 1e-7, "10-bit neutral chroma");
    assert!(((read10(960) - cm) * cs - 0.5).abs() < 1e-6, "10-bit chroma maximum");
    let (yo, ys, _, cm) = yuv_levels(false, false);
    assert!(((235.0 / 255.0 - yo) * ys - 1.0).abs() < 1e-6, "8-bit white");
    assert_eq!(cm, 128.0 / 255.0, "8-bit neutral chroma");
}

/// 10-bit white and grey through the GPU (where 16-bit textures exist).
#[test]
fn p010_white_is_white_and_grey_is_grey() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    if !device.features().contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM) {
        return eprintln!("skipped: no 16-bit textures");
    }
    let p010 = |y10: u16| {
        let (w, h) = (64u32, 36u32);
        let word = |v: u16| (v << 6).to_le_bytes();
        let luma: Vec<u8> = (0..w * h).flat_map(|_| word(y10)).collect();
        let chroma: Vec<u8> = (0..w * h / 2).flat_map(|_| word(512)).collect();
        Arc::new(VideoFrame {
            pts: Time::ZERO,
            duration: Time::from_seconds(1),
            width: w,
            height: h,
            format: PixelFormat::P010,
            color: ColorTags { primaries: "bt709".into(), transfer: "bt709".into(), matrix: "bt709".into(), full_range: false },
            data: FrameData::Cpu { planes: vec![luma, chroma], strides: vec![w as usize * 2, w as usize * 2] },
        })
    };
    let mut c = Compositor::new(&device);
    let mut shot = |f| {
        c.render(&device, &queue, &plan(64, 36), &[layer(f, 100.0, 1.0)], (64, 36), WorkingSpace::AcesCg);
        px(&c.read_output(&device, &queue).unwrap(), 32, 18)
    };
    assert_eq!(&shot(p010(940))[..3], &[255, 255, 255], "10-bit white");
    let grey = shot(p010(505)); // (505-64)/876 = 0.503: clear of a rounding edge
    assert!(grey[0] == grey[1] && grey[1] == grey[2] && (127..=129).contains(&grey[1]), "10-bit grey: {grey:?}");
}

#[test]
fn motion_scale_letterboxes_and_opacity_blends() {
    let Some(img) = render(&[layer(gray(64, 36, 235), 50.0, 0.5)], WorkingSpace::LinearRec709) else {
        return eprintln!("skipped: no GPU");
    };
    // Half size: the corner is black, the centre is the layer.
    assert_eq!(&px(&img, 2, 2)[..3], &[0, 0, 0]);
    // White at 50% over black: linear 0.5 → 0.5^(1/2.4) ≈ 0.749 → 191.
    let c = px(&img, 32, 18)[0];
    assert!((186..=196).contains(&c), "{c}");
}

#[test]
fn plugin_wgsl_runs_as_an_effect() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    // The SDK example, loaded the way the engine loads it.
    let lib = ve_builtins::linked()[0]();
    let name = lib.name().to_string();
    let fx = ve_plugin_host::native::load(Arc::from(lib), Some(&name)).unwrap().remove(0);
    let mut l = layer(gray(64, 36, 16), 100.0, 1.0); // black…
    l.effects.push(GpuEffect { key: fx.plugin.id.clone(), wgsl: fx.wgsl.unwrap().into(), params: vec![[1.0, 0.0, 0.0, 0.0]], time: 0.0, mips: true, table: None, masks: vec![] });
    let mut c = Compositor::new(&device);
    c.render(&device, &queue, &plan(64, 36), &[l], (64, 36), WorkingSpace::LinearRec709);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    let img = c.read_output(&device, &queue).unwrap();
    // …inverted to white.
    assert!(px(&img, 32, 18)[0] > 250, "{:?}", px(&img, 32, 18));
}

#[test]
fn quad_maths() {
    // Unscaled, centred: the corners are the clip-space corners.
    let m = Motion { position: [960.0, 540.0], scale: 100.0, rotation: 0.0, anchor: [960.0, 540.0], crop: [0.0; 4] };
    let q = quad(&m, (1920.0, 1080.0), (1920.0, 1080.0));
    assert_eq!(q[0], [-1.0, 1.0, 0.0, 0.0]);
    assert_eq!(q[3], [1.0, -1.0, 1.0, 1.0]);
    // 90° rotation turns the top-left corner to the top-right.
    let r = quad(&Motion { rotation: 90.0, anchor: [540.0, 540.0], ..m }, (1080.0, 1080.0), (1920.0, 1080.0));
    assert!((r[0][1] - 1.0).abs() < 1e-4);
}

/// A full-range NV12 grey at `code`/255 with the given transfer, in BT.2020.
fn hdr_gray(code: u8, transfer: &str) -> Arc<VideoFrame> {
    let (w, h) = (64u32, 36u32);
    Arc::new(VideoFrame {
        pts: Time::ZERO,
        duration: Time::from_seconds(1),
        width: w,
        height: h,
        format: PixelFormat::Nv12,
        color: ColorTags { primaries: "bt2020".into(), transfer: transfer.into(), matrix: "bt2020nc".into(), full_range: true },
        data: FrameData::Cpu { planes: vec![vec![code; (w * h) as usize], vec![128; (w * h / 2) as usize]], strides: vec![w as usize, w as usize] },
    })
}

#[test]
fn hdr_reference_white_is_display_white() {
    let shade = |f| render(&[layer(f, 100.0, 1.0)], WorkingSpace::AcesCg).map(|img| px(&img, 32, 18)[1]);
    // HLG 75% is reference white: near the top, not two stops down (~146).
    let Some(hlg) = shade(hdr_gray(191, "arib-std-b67")) else { return eprintln!("skipped: no GPU") };
    assert!((238..=252).contains(&hlg), "HLG reference white shows as {hlg}");
    // PQ 100 cd/m² is half of reference white: mid-grey, not clipped (255).
    let pq = shade(hdr_gray(130, "smpte2084")).unwrap();
    assert!((185..=197).contains(&pq), "PQ 100 cd/m² shows as {pq}");
    // PQ 1000 cd/m² highlights roll off into range rather than clip hard.
    let bright = shade(hdr_gray(192, "smpte2084")).unwrap();
    assert!(bright >= 250, "PQ 1000 cd/m² shows as {bright}");
}

#[test]
fn a_readback_is_not_disturbed_by_the_next_render() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let mut c = Compositor::new(&device);
    c.render(&device, &queue, &plan(64, 36), &[layer(gray(64, 36, 16), 100.0, 1.0)], (64, 36), WorkingSpace::AcesCg);
    let black = c.start_readback(&device, &queue).unwrap();
    c.render(&device, &queue, &plan(64, 36), &[layer(gray(64, 36, 235), 100.0, 1.0)], (64, 36), WorkingSpace::AcesCg);
    let white = c.start_readback(&device, &queue).unwrap();
    assert!(px(&black.finish(&device).unwrap(), 32, 18)[0] < 5);
    assert!(px(&white.finish(&device).unwrap(), 32, 18)[0] > 250);
}

/// A 1-pixel black/white checkerboard shrunk to a fifth: with a mip chain it
/// averages to an even grey. Bilinear alone samples texel centres at 5× and
/// aliases into a coarse black/white checker.
#[test]
fn downscaled_layers_are_filtered() {
    let (w, h) = (320u32, 180u32);
    let luma: Vec<u8> = (0..h).flat_map(|y| (0..w).map(move |x| if (x + y) % 2 == 0 { 16 } else { 235 })).collect();
    let frame = Arc::new(VideoFrame {
        pts: Time::ZERO,
        duration: Time::from_seconds(1),
        width: w,
        height: h,
        format: PixelFormat::Nv12,
        color: ColorTags { primaries: "bt709".into(), transfer: "bt709".into(), matrix: "bt709".into(), full_range: false },
        data: FrameData::Cpu { planes: vec![luma, vec![128; (w * h / 2) as usize]], strides: vec![w as usize, w as usize] },
    });
    let Some(img) = render(&[layer(frame, 20.0, 1.0)], WorkingSpace::LinearRec709) else { return eprintln!("skipped: no GPU") };
    // Linear average of black and white is 0.5 → 0.5^(1/2.4) ≈ 191, everywhere.
    for (x, y) in [(10, 10), (31, 17), (32, 18), (50, 30)] {
        let c = px(&img, x, y)[0];
        assert!((184..=198).contains(&c), "({x},{y}) = {c}");
    }
}

/// A picture shown small is decoded straight to the mip level it is read
/// at; that is the level a whole decode and its chain would make, so the
/// monitor shows the same pixels. Detail at every scale: noise, in colour.
#[test]
fn small_pictures_decoded_small_match_the_whole_decode() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let (w, h) = (640u32, 360u32);
    let mut seed = 0x9e37_79b9u32;
    let mut noise = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (16 + seed % 220) as u8
            })
            .collect()
    };
    let frame = Arc::new(VideoFrame {
        pts: Time::ZERO,
        duration: Time::from_seconds(1),
        width: w,
        height: h,
        format: PixelFormat::Nv12,
        color: ColorTags { primaries: "bt709".into(), transfer: "bt709".into(), matrix: "bt709".into(), full_range: false },
        data: FrameData::Cpu { planes: vec![noise((w * h) as usize), noise((w * h / 2) as usize)], strides: vec![w as usize, w as usize] },
    });
    for scale in [40.0, 20.0, 10.0, 4.0] {
        let shown = |boxed: bool| {
            let mut c = Compositor::new(&device);
            c.set_box_decode(boxed);
            c.render(&device, &queue, &plan(160, 90), &[layer(frame.clone(), scale, 1.0)], (160, 90), WorkingSpace::AcesCg);
            c.read_output(&device, &queue).unwrap()
        };
        let (a, b) = (shown(true), shown(false));
        let worst = a.2.iter().zip(&b.2).map(|(x, y)| x.abs_diff(*y)).max().unwrap();
        assert!(worst <= 1, "scale {scale}%: differs by up to {worst} code values");
    }
}

/// Rendering again with nothing changed gives the same picture (cached
/// buffers and bind groups are rewritten, not stale), and a new frame in
/// the same slot shows.
#[test]
fn steady_and_changing_frames_render_right() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let mut c = Compositor::new(&device);
    let mut shot = |l: &RenderLayer| {
        c.render(&device, &queue, &plan(64, 36), std::slice::from_ref(l), (64, 36), WorkingSpace::AcesCg);
        px(&c.read_output(&device, &queue).unwrap(), 32, 18)[0]
    };
    let dark = layer(gray(64, 36, 60), 100.0, 1.0);
    let a = shot(&dark);
    assert_eq!(shot(&dark), a);
    let light = layer(gray(64, 36, 200), 100.0, 1.0);
    assert!(shot(&light) > a + 50);
    let half = RenderLayer { opacity: 0.5, ..light.clone() };
    assert!(shot(&half) < shot(&light));
}

/// The deep output keeps 10-bit steps that the 8-bit monitor merges.
#[test]
fn deep_output_keeps_ten_bit_steps() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    if !device.features().contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM) {
        return eprintln!("skipped: no 16-bit textures");
    }
    // 64 columns, one 10-bit code each: 400, 401, … 463.
    let (w, h) = (64u32, 2u32);
    let word = |v: u16| (v << 6).to_le_bytes();
    let luma: Vec<u8> = (0..h).flat_map(|_| (0..w).flat_map(move |x| word(400 + x as u16))).collect();
    let chroma: Vec<u8> = (0..w * h / 2).flat_map(|_| word(512)).collect();
    let frame = Arc::new(VideoFrame {
        pts: Time::ZERO,
        duration: Time::from_seconds(1),
        width: w,
        height: h,
        format: PixelFormat::P010,
        color: ColorTags { primaries: "bt709".into(), transfer: "bt709".into(), matrix: "bt709".into(), full_range: false },
        data: FrameData::Cpu { planes: vec![luma, chroma], strides: vec![w as usize * 2, w as usize * 2] },
    });
    let mut l = layer(frame, 100.0, 1.0);
    l.motion.position = [w as f32 / 2.0, h as f32 / 2.0];
    let levels = |deep: bool| {
        let mut c = Compositor::new(&device);
        c.set_deep_output(deep);
        c.render(&device, &queue, &FramePlan { time: Time::ZERO, width: w, height: h, layers: vec![], proxies: false }, &[l.clone()], (w, h), WorkingSpace::LinearRec709);
        let rb = c.start_readback(&device, &queue).unwrap();
        let bpp = rb.bytes_per_pixel() as usize;
        let (_, _, px) = rb.finish(&device).unwrap();
        let green: Vec<u32> = (0..w as usize)
            .map(|x| if bpp == 8 { u16::from_le_bytes([px[x * 8 + 2], px[x * 8 + 3]]) as u32 } else { px[x * 4 + 1] as u32 })
            .collect();
        assert!(green.windows(2).all(|p| p[1] >= p[0]), "a ramp stays a ramp: {green:?}");
        let mut d = green.clone();
        d.dedup();
        d.len()
    };
    let (deep, eight) = (levels(true), levels(false));
    assert_eq!(deep, 64, "every 10-bit step survives the deep output");
    assert!(eight < 24, "the 8-bit monitor merges them ({eight} levels)");
}

#[test]
fn the_grade_effect_compiles_and_grades() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let info = ve_plugin_host::intrinsic::all().into_iter().find(|i| i.plugin.id == ve_plugin_host::intrinsic::GRADE).unwrap();
    let index = |id: &str| info.params.iter().position(|p| p.id == id).unwrap();
    let grade = |set: &[(&str, f32)]| {
        let mut params: Vec<[f32; 4]> = info.params.iter().map(|p| p.default.map(|d| d as f32)).collect();
        for (id, v) in set {
            params[index(id)][0] = *v;
        }
        let mut l = layer(gray(64, 36, 126), 100.0, 1.0);
        l.effects.push(GpuEffect { key: "grade".into(), wgsl: info.wgsl.clone().unwrap().into(), params, time: 0.0, mips: true, table: None, masks: vec![] });
        let mut c = Compositor::new(&device);
        c.render(&device, &queue, &plan(64, 36), &[l], (64, 36), WorkingSpace::AcesCg);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        px(&c.read_output(&device, &queue).unwrap(), 32, 18)
    };
    // At its defaults it leaves the picture alone.
    let p = grade(&[]);
    assert!(p[..3].iter().all(|c| (126..=130).contains(c)), "neutral grade changed grey: {p:?}");
    // A stop up is brighter; warm is redder than blue; no saturation is grey.
    let up = grade(&[("exposure", 1.0)]);
    assert!(up[1] > p[1] + 20, "{up:?}");
    let warm = grade(&[("temperature", 100.0)]);
    assert!(warm[0] > warm[2] + 20, "{warm:?}");
    let grey = grade(&[("temperature", 100.0), ("saturation", 0.0)]);
    assert!((grey[0] as i32 - grey[2] as i32).abs() <= 2, "{grey:?}");
    // Lifting the shadows brightens a dark grey; pulling contrast flattens.
    let lifted = grade(&[("lift_level", 1.0)]);
    assert!(lifted[1] > p[1], "{lifted:?}");
}

/// A texture's RGBA8 pixels.
fn read_rgba(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture) -> (u32, u32, Vec<u8>) {
    let (w, h) = (tex.width(), tex.height());
    let row = (w * 4).div_ceil(256) * 256;
    let buf = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (row * h) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
    let mut enc = device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(h) } },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    queue.submit([enc.finish()]);
    buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let data = buf.slice(..).get_mapped_range().unwrap();
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        out.extend_from_slice(&data[(y * row) as usize..(y * row + w * 4) as usize]);
    }
    (w, h, out)
}

#[test]
fn scopes_measure_a_flat_grey() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let mut c = Compositor::new(&device);
    c.render(&device, &queue, &plan(64, 36), &[layer(gray(64, 36, 126), 100.0, 1.0)], (64, 36), WorkingSpace::LinearRec709);
    let picture = c.output().unwrap();
    let level = px(&c.read_output(&device, &queue).unwrap(), 32, 18)[1] as u32;
    let mut scopes = scopes::Scopes::new(&device);
    let lit = |img: &(u32, u32, Vec<u8>), x: u32, y: u32| px(img, x, y)[1] > 60;

    // Waveform: one bright line at the grey's level, nothing elsewhere.
    scopes.render(&device, &queue, picture, scopes::ScopeKind::Waveform);
    let img = read_rgba(&device, &queue, scopes.output().unwrap());
    let row = 255 - level;
    assert!(lit(&img, 100, row) && lit(&img, 700, row), "the grey's line at row {row}");
    assert!(!lit(&img, 100, row - 10) && !lit(&img, 100, row + 10), "dark away from it");

    // Vectorscope: a grey has no chroma, so a dot at the centre.
    scopes.render(&device, &queue, picture, scopes::ScopeKind::Vectorscope);
    let img = read_rgba(&device, &queue, scopes.output().unwrap());
    assert_eq!((img.0, img.1), (256, 256));
    assert!(lit(&img, 128, 128) && !lit(&img, 200, 60), "centre lit, edge dark");

    // Histogram: every channel's column at that level reaches the top.
    scopes.render(&device, &queue, picture, scopes::ScopeKind::Histogram);
    let img = read_rgba(&device, &queue, scopes.output().unwrap());
    let col = level * img.0 / 256 + 1;
    assert!(px(&img, col, 2)[0] > 100 && px(&img, col, 2)[2] > 100, "a full bar at {col}: {:?}", px(&img, col, 2));
    assert!(px(&img, 20, 250)[0] < 10, "no bar elsewhere");
}

/// The ABI's colour rule: a colour parameter is stored as the picker shows
/// it and reaches shaders linear in the working space, so a picked 50 %
/// grey comes back on the monitor as 50 % grey (128) in either working
/// space; and a 50 % grey matte, drawn by a generator, reads the same.
#[test]
fn a_picked_colour_comes_back_unchanged() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let fill = "@fragment\nfn effect(i: EffectIn) -> @location(0) vec4<f32> {\n    let c = params.values[0];\n    return vec4<f32>(c.rgb * c.a, c.a);\n}\n";
    for space in [WorkingSpace::AcesCg, WorkingSpace::LinearRec709] {
        for (picked, expect) in [([0.5, 0.5, 0.5, 1.0], [128, 128, 128]), ([0.8, 0.3, 0.1, 1.0], [204, 77, 26])] {
            let mut l = layer(gray(64, 36, 16), 100.0, 1.0);
            l.effects.push(GpuEffect { key: "fill".into(), wgsl: fill.into(), params: vec![display_color_to_working(picked, space)], time: 0.0, mips: true, table: None, masks: vec![] });
            let mut c = Compositor::new(&device);
            c.render(&device, &queue, &plan(64, 36), &[l], (64, 36), space);
            assert!(c.errors.is_empty(), "{:?}", c.errors);
            let p = px(&c.read_output(&device, &queue).unwrap(), 32, 18);
            for k in 0..3 {
                assert!((p[k] as i32 - expect[k]).abs() <= 1, "{space:?} {picked:?}: {p:?}");
            }
        }
        // A grey matte: the generator draws the stored value as is.
        let matte = generate::picture("ve.color", &[("color".into(), ve_model::Value::Color([0.5, 0.5, 0.5, 1.0]))], 64, 36, 1.0).unwrap();
        let mut c = Compositor::new(&device);
        c.render(&device, &queue, &plan(64, 36), &[layer(matte, 100.0, 1.0)], (64, 36), space);
        let p = px(&c.read_output(&device, &queue).unwrap(), 32, 18);
        assert!((p[1] as i32 - 128).abs() <= 1, "{space:?} matte: {p:?}");
    }
}

/// Black on the left half, white on the right (display-referred RGBA).
fn halves(w: u32, h: u32) -> Arc<VideoFrame> {
    let px: Vec<u8> = (0..h).flat_map(|_| (0..w).flat_map(move |x| if x < w / 2 { [0, 0, 0, 255] } else { [255, 255, 255, 255] })).collect();
    Arc::new(VideoFrame {
        pts: Time::ZERO,
        duration: Time::from_seconds(1),
        width: w,
        height: h,
        format: PixelFormat::Rgba8,
        color: ColorTags { primaries: "bt709".into(), transfer: "srgb".into(), matrix: "bt709".into(), full_range: true },
        data: FrameData::Cpu { planes: vec![px], strides: vec![w as usize * 4] },
    })
}

fn probe(key: &str, body: &str) -> GpuEffect {
    let wgsl = format!("@fragment\nfn effect(i: EffectIn) -> @location(0) vec4<f32> {{\n    {body}\n}}\n");
    GpuEffect { key: key.into(), wgsl: wgsl.into(), params: vec![], time: 0.0, mips: true, table: None, masks: vec![] }
}

/// `scale` is texels per full-quality pixel of the picture being drawn.
/// A clip's effects run at the size it is shown, so in a half-size preview
/// they see 0.5 — as does a transition, drawing the sequence frame.
#[test]
fn effects_see_scale_in_their_own_texels() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let show_scale = "return vec4<f32>(vec3<f32>(params.scale), 1.0);";
    let half = plan(32, 18);
    let at = |l: RenderLayer| {
        let mut c = Compositor::new(&device);
        c.render(&device, &queue, &half, &[l], (64, 36), WorkingSpace::LinearRec709);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        px(&c.read_output(&device, &queue).unwrap(), 16, 9)[0]
    };
    let mut clip = layer(gray(64, 36, 16), 100.0, 1.0);
    clip.effects.push(probe("scale", show_scale));
    // Linear 0.5 on the monitor: 0.5^(1/2.4) ≈ 0.749 → 191.
    assert!((189..=193).contains(&at(clip)), "a clip's effect, run at the half-size preview's size, sees 0.5");
    let mut tr = layer(gray(64, 36, 16), 100.0, 1.0);
    tr.transition = Some(Box::new(RenderTransition { effect: probe("scale-tr", show_scale), progress: 0.5, incoming: None, self_incoming: false }));
    // Linear 0.5 on the monitor: 0.5^(1/2.4) ≈ 0.749 → 191.
    assert!((189..=193).contains(&at(tr)), "a transition sees the preview's 0.5");
}

/// Effects and transitions can read their sources' mip chains: the
/// smallest level of a half-black, half-white picture is mid grey.
#[test]
fn effect_sources_carry_mip_chains() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let render = |l: RenderLayer| {
        let mut c = Compositor::new(&device);
        c.render(&device, &queue, &plan(64, 36), &[l], (64, 36), WorkingSpace::LinearRec709);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        px(&c.read_output(&device, &queue).unwrap(), 8, 18)[0]
    };
    let mut l = layer(halves(64, 36), 100.0, 1.0);
    l.effects.push(probe("mips", "return textureSampleLevel(source, source_sampler, i.uv, 20.0);"));
    let grey = render(l);
    assert!((186..=196).contains(&grey), "an effect's source: {grey}");
    let mut t = layer(gray(64, 36, 16), 100.0, 1.0);
    let incoming = layer(halves(64, 36), 100.0, 1.0);
    t.transition = Some(Box::new(RenderTransition { effect: probe("mips-tr", "return textureSampleLevel(source_b, source_sampler, i.uv, 20.0);"), progress: 0.5, incoming: Some(incoming), self_incoming: false }));
    let grey = render(t);
    assert!((186..=196).contains(&grey), "a transition's incoming source: {grey}");
}

/// A phone held upright stores landscape and says "turn 90° clockwise":
/// the stored right half (white) ends up at the bottom, in a portrait frame.
#[test]
fn turned_pictures_stand_upright() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    // Stored 64×36 landscape; upright 36×64, in a 36×64 sequence.
    let mut l = RenderLayer::of_frame(halves(64, 36), Motion { position: [18.0, 32.0], scale: 100.0, rotation: 0.0, anchor: [18.0, 32.0], crop: [0.0; 4] }, 1.0);
    l.size = (36, 64);
    l.turn = 90;
    let mut c = Compositor::new(&device);
    c.render(&device, &queue, &plan(36, 64), &[l], (36, 64), WorkingSpace::LinearRec709);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    let img = c.read_output(&device, &queue).unwrap();
    assert_eq!((img.0, img.1), (36, 64));
    assert!(px(&img, 18, 10)[0] < 10, "top is the stored left half (black): {:?}", px(&img, 18, 10));
    assert!(px(&img, 18, 54)[0] > 245, "bottom is the stored right half (white): {:?}", px(&img, 18, 54));
    assert_eq!(turn_uv([0.25, 0.75], 270), [0.25, 0.25], "270: the stored picture's point under an upright one");
}

/// Effect shaders compiled ahead, on another thread, are the ones a
/// compositor sharing the cache draws with: nothing compiles on the frame.
#[test]
fn warmed_effect_shaders_are_shared() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let pipes = EffectPipelines::new(&device);
    let fx = probe("warm-me", "return vec4<f32>(1.0, 1.0, 1.0, 1.0);");
    let (p, f) = (pipes.clone(), fx.clone());
    std::thread::spawn(move || p.warm(&[f])).join().unwrap();
    assert!(pipes.has("warm-me"));
    let mut c = Compositor::with_pipelines(&device, pipes.clone());
    let mut l = layer(gray(64, 36, 16), 100.0, 1.0);
    l.effects.push(fx);
    c.render(&device, &queue, &plan(64, 36), &[l], (64, 36), WorkingSpace::LinearRec709);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    assert_eq!(px(&c.read_output(&device, &queue).unwrap(), 32, 18)[0], 255);
    assert!(Arc::ptr_eq(&pipes, &c.pipelines()));
}

/// Twice as bright, wherever there is anything.
fn double() -> GpuEffect {
    probe("double", "let s = textureSampleLevel(source, source_sampler, i.uv, 0.0); return vec4<f32>(s.rgb * 2.0, s.a);")
}

/// An adjustment layer over a 64×36 sequence.
fn adjustment(effects: Vec<GpuEffect>) -> RenderLayer {
    RenderLayer { source: LayerSource::Backdrop, effects, size: (64, 36), ..layer(gray(64, 36, 0), 100.0, 1.0) }
}

/// An adjustment layer's effects work on what is under it, only there, only
/// where it lies, and by its opacity; what is above it is left alone.
#[test]
fn adjustment_layers_adjust_what_is_under_them() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let mut c = Compositor::new(&device);
    let mut shot = |layers: &[RenderLayer]| {
        c.render(&device, &queue, &plan(64, 36), layers, (64, 36), WorkingSpace::LinearRec709);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        c.read_output(&device, &queue).unwrap()
    };
    // Display values: twice the light is 2^(1/2.4) times the signal.
    let under = || layer(gray(64, 36, 100), 100.0, 1.0);
    let base = px(&shot(&[under()]), 32, 18)[1] as f32;
    let near = |p: [u8; 4], light: f32| {
        let want = base * light.powf(1.0 / 2.4);
        assert!((p[1] as f32 - want).abs() <= 1.5 && p[0] == p[1] && p[3] == 255, "{p:?}, wanted {want}");
    };
    near(px(&shot(&[under(), adjustment(vec![double()])]), 32, 18), 2.0);
    // With nothing to do, nothing changes; half opaque, half the change.
    near(px(&shot(&[under(), adjustment(vec![])]), 32, 18), 1.0);
    near(px(&shot(&[under(), RenderLayer { opacity: 0.5, ..adjustment(vec![double()]) }]), 32, 18), 1.5);
    // Cropped to its left half, the right is as it was. The picture under it
    // stays where it is when the layer is moved.
    let mut half = adjustment(vec![double()]);
    half.motion.crop[2] = 50.0;
    let img = shot(&[under(), half.clone()]);
    near(px(&img, 10, 18), 2.0);
    near(px(&img, 54, 18), 1.0);
    half.motion.position[0] += 32.0;
    let img = shot(&[under(), half]);
    near(px(&img, 10, 18), 1.0);
    near(px(&img, 54, 18), 2.0);
    // Two of them add up; a small clip above is not touched.
    let above = RenderLayer { motion: Motion { scale: 25.0, ..under().motion }, ..under() };
    let img = shot(&[under(), adjustment(vec![double()]), adjustment(vec![double()]), above]);
    near(px(&img, 4, 4), 4.0);
    near(px(&img, 32, 18), 1.0);
    // Where nothing is under it there is nothing to adjust.
    let small = RenderLayer { motion: Motion { scale: 25.0, ..under().motion }, ..under() };
    let img = shot(&[small, adjustment(vec![double()])]);
    assert_eq!(px(&img, 2, 2), [0, 0, 0, 255]);
    near(px(&img, 32, 18), 2.0);
    // In a nest it adjusts the nest, not the film.
    let nest = RenderLayer { source: LayerSource::Nested(Box::new(NestedLayers { width: 64, height: 36, seq_size: (64, 36), layers: vec![small_under(), adjustment(vec![double()])] })), ..under() };
    let img = shot(&[under(), nest]);
    near(px(&img, 4, 4), 1.0);
    near(px(&img, 32, 18), 2.0);

    fn small_under() -> RenderLayer {
        let u = layer(gray(64, 36, 100), 100.0, 1.0);
        RenderLayer { motion: Motion { scale: 25.0, ..u.motion }, ..u }
    }
}

/// A dissolve into an adjustment layer brings its change in little by
/// little, over the picture under it, which never fades.
#[test]
fn adjustment_layers_fade_in() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let dissolve = ve_plugin_host::intrinsic::all().into_iter().find(|i| i.plugin.id == ve_plugin_host::intrinsic::DISSOLVE).unwrap();
    let mut c = Compositor::new(&device);
    let mut at = |progress: f32, self_incoming: bool| {
        let effect = GpuEffect { key: "dissolve".into(), wgsl: dissolve.wgsl.clone().unwrap().into(), params: vec![], time: 0.0, mips: false, table: None, masks: vec![] };
        let fading = RenderLayer { transition: Some(Box::new(RenderTransition { effect, progress, incoming: None, self_incoming })), ..adjustment(vec![double()]) };
        c.render(&device, &queue, &plan(64, 36), &[layer(gray(64, 36, 100), 100.0, 1.0), fading], (64, 36), WorkingSpace::LinearRec709);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        px(&c.read_output(&device, &queue).unwrap(), 32, 18)[1] as f32
    };
    let (none, half, all) = (at(0.0, true), at(0.5, true), at(1.0, true));
    assert!((all / none - 2f32.powf(1.0 / 2.4)).abs() < 0.02 && (half / none - 1.5f32.powf(1.0 / 2.4)).abs() < 0.02, "{none} {half} {all}");
    assert!((at(0.25, false) / none - 1.75f32.powf(1.0 / 2.4)).abs() < 0.02, "and out again");
}

fn shape(points: &[[f32; 2]]) -> GpuMask {
    GpuMask { points: points.to_vec(), feather: 0.0, expansion: 0.0, opacity: 1.0, inverted: false, mode: ve_model::MaskMode::Add }
}

fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> GpuMask {
    shape(&[[x0, y0], [x1, y0], [x1, y1], [x0, y1]])
}

/// Masks keep an effect to their shapes — feathered, inverted, joined, part
/// opaque — and the rest of the picture stays exactly as it was.
#[test]
fn masks_keep_effects_to_their_shapes() {
    use ve_model::MaskMode::*;
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let mut c = Compositor::new(&device);
    let mut shot = |layers: &[RenderLayer]| {
        c.render(&device, &queue, &plan(64, 36), layers, (64, 36), WorkingSpace::LinearRec709);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        c.read_output(&device, &queue).unwrap()
    };
    let under = || layer(gray(64, 36, 100), 100.0, 1.0);
    let base = px(&shot(&[under()]), 32, 18)[1] as f32;
    // The light at (x, y), as a multiple of the clip's.
    let light = |img: &(u32, u32, Vec<u8>), x: u32, y: u32| (px(img, x, y)[1] as f32 / base).powf(2.4);
    let near = |a: f32, b: f32| assert!((a - b).abs() < 0.05, "{a}, wanted {b}");
    let with = |masks: Vec<GpuMask>| RenderLayer { effects: vec![GpuEffect { masks, ..double() }], ..under() };

    let img = shot(&[with(vec![rect(10.0, 10.0, 30.0, 26.0)])]);
    near(light(&img, 20, 18), 2.0);
    near(light(&img, 40, 18), 1.0);
    near(light(&img, 20, 5), 1.0);
    let img = shot(&[with(vec![GpuMask { inverted: true, ..rect(10.0, 10.0, 30.0, 26.0) }])]);
    near(light(&img, 20, 18), 1.0);
    near(light(&img, 40, 18), 2.0);
    near(light(&shot(&[with(vec![GpuMask { opacity: 0.5, ..rect(10.0, 10.0, 30.0, 26.0) }])]), 20, 18), 1.5);
    // Feathered: half-way at the edge, all of it well inside.
    let img = shot(&[with(vec![GpuMask { feather: 16.0, ..rect(32.0, -100.0, 200.0, 100.0) }])]);
    let across: Vec<f32> = (20..46).map(|x| light(&img, x, 18)).collect();
    assert!(across.windows(2).all(|w| w[1] >= w[0] - 0.02), "{across:?}");
    near((light(&img, 31, 18) + light(&img, 32, 18)) / 2.0, 1.5);
    near(light(&img, 22, 18), 1.0);
    near(light(&img, 42, 18), 2.0);
    // Grown by 5.
    near(light(&shot(&[with(vec![GpuMask { expansion: 5.0, ..rect(10.0, 10.0, 30.0, 26.0) }])]), 33, 18), 2.0);
    // Two joined, one taken from another, and only where both are.
    let (a, b) = (rect(5.0, 5.0, 30.0, 30.0), rect(20.0, 5.0, 50.0, 30.0));
    let at = |img: &(u32, u32, Vec<u8>)| [10, 25, 40, 60].map(|x| (light(img, x, 18) * 10.0).round() / 10.0);
    assert_eq!(at(&shot(&[with(vec![a.clone(), b.clone()])])), [2.0, 2.0, 2.0, 1.0]);
    assert_eq!(at(&shot(&[with(vec![a.clone(), GpuMask { mode: Subtract, ..b.clone() }])])), [2.0, 1.0, 1.0, 1.0]);
    assert_eq!(at(&shot(&[with(vec![a.clone(), GpuMask { mode: Intersect, ..b.clone() }])])), [1.0, 2.0, 1.0, 1.0]);
    // A hollow shape (its notch is outside it).
    let l = shape(&[[5.0, 5.0], [55.0, 5.0], [55.0, 30.0], [30.0, 10.0], [5.0, 30.0]]);
    let img = shot(&[with(vec![l])]);
    near(light(&img, 30, 7), 2.0);
    near(light(&img, 30, 22), 1.0);
    // Each effect has its own, and an unmasked one after is everywhere.
    let mut two = with(vec![a.clone()]);
    two.effects.push(double());
    let img = shot(&[two]);
    near(light(&img, 10, 18), 4.0);
    near(light(&img, 60, 18), 2.0);

    // The layer's own mask cuts it out: what is under it shows.
    let white = RenderLayer { masks: vec![a.clone()], ..layer(gray(64, 36, 235), 100.0, 1.0) };
    let img = shot(&[under(), white]);
    assert_eq!(px(&img, 10, 18)[1], 255);
    near(light(&img, 60, 18), 1.0);
    // On an adjustment layer, both its effects' and its own.
    let img = shot(&[under(), adjustment(vec![GpuEffect { masks: vec![a.clone()], ..double() }])]);
    assert_eq!(at(&img), [2.0, 2.0, 1.0, 1.0]);
    let img = shot(&[under(), RenderLayer { masks: vec![a], ..adjustment(vec![double()]) }]);
    assert_eq!(at(&img), [2.0, 2.0, 1.0, 1.0]);
}

/// A mask is in the picture at full quality: shown small, it covers the
/// same part.
#[test]
fn masks_cover_the_same_at_any_size() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    let mut c = Compositor::new(&device);
    let big = layer(gray(640, 360, 100), 10.0, 1.0);
    let l = RenderLayer { effects: vec![GpuEffect { masks: vec![rect(0.0, 0.0, 320.0, 360.0)], ..double() }], ..big };
    c.render(&device, &queue, &plan(64, 36), &[l], (64, 36), WorkingSpace::LinearRec709);
    let img = c.read_output(&device, &queue).unwrap();
    assert!(px(&img, 28, 18)[1] > px(&img, 36, 18)[1] + 20, "{:?} {:?}", px(&img, 28, 18), px(&img, 36, 18));
    assert_eq!(px(&img, 2, 2), px(&img, 28, 18));
}

/// HDR out: PQ and HLG footage leave as the numbers they came in as, above
/// white too; white is at 203 cd/m² whatever it came from; and the monitor
/// is as it was.
#[test]
fn hdr_goes_through_untouched() {
    use ve_ports::OutputColor;
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    // Flat patches of full-range 16-bit… as P010, 8 wide each: R'G'B' to 2020
    // YCbCr, limited range.
    let patches = [[0.1f64, 0.1, 0.1], [0.58, 0.58, 0.58], [0.75, 0.75, 0.75], [0.7, 0.4, 0.3], [0.3, 0.5, 0.7], [0.72, 0.7, 0.35], [0.0, 0.0, 0.0], [0.65, 0.65, 0.65]];
    let (w, h) = (patches.len() as u32 * 8, 8u32);
    let frame = |transfer: &str| {
        let ten = |v: f64| ((v.round() as u16) << 6).to_le_bytes();
        let (mut luma, mut chroma) = (Vec::new(), Vec::new());
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = patches[x as usize / 8];
                let l = 0.2627 * r + 0.6780 * g + 0.0593 * b;
                luma.extend(ten(64.0 + 876.0 * l));
                if y % 2 == 0 && x % 2 == 0 {
                    chroma.extend(ten(512.0 + 896.0 * (b - l) / 1.8814));
                    chroma.extend(ten(512.0 + 896.0 * (r - l) / 1.4746));
                }
            }
        }
        let color = ColorTags { primaries: "bt2020".into(), transfer: transfer.into(), matrix: "bt2020nc".into(), full_range: false };
        let data = FrameData::Cpu { planes: vec![luma, chroma], strides: vec![w as usize * 2; 2] };
        Arc::new(VideoFrame { pts: Time::ZERO, duration: Time::from_seconds(1), width: w, height: h, format: PixelFormat::P010, color, data })
    };
    let shot = |f: Arc<VideoFrame>, color: OutputColor, space: WorkingSpace| {
        let mut l = layer(f, 100.0, 1.0);
        l.motion.position = [w as f32 / 2.0, h as f32 / 2.0];
        let mut c = Compositor::new(&device);
        c.set_deep_output(true);
        c.set_output_color(color);
        c.render(&device, &queue, &plan(w, h), &[l], (w, h), space);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        let (_, _, px) = c.read_output(&device, &queue).unwrap();
        (0..patches.len()).map(|i| {
            let at = ((4 * w as usize) + i * 8 + 4) * 8;
            [0, 2, 4].map(|k| u16::from_le_bytes([px[at + k], px[at + k + 1]]) as f64 / 65535.0)
        }).collect::<Vec<_>>()
    };
    let near = |got: &[[f64; 3]], want: &[[f64; 3]], what: &str| {
        for (a, b) in got.iter().zip(want) {
            assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.004), "{what}: {a:.3?}, wanted {b:.3?}\n{got:.3?}");
        }
    };
    for space in [WorkingSpace::AcesCg, WorkingSpace::LinearRec709] {
        near(&shot(frame("smpte2084"), OutputColor::Pq, space), &patches, "PQ to PQ");
        near(&shot(frame("arib-std-b67"), OutputColor::Hlg, space), &patches, "HLG to HLG");
        // From one to the other: greys by the standard's own table. HLG 0.75
        // is 203 cd/m², PQ 0.581.
        let pq = shot(frame("arib-std-b67"), OutputColor::Pq, space);
        assert!((pq[2][0] - 0.5807).abs() < 0.003, "{:?}", pq[2]);
        let hlg = shot(frame("smpte2084"), OutputColor::Hlg, space);
        assert!((hlg[1][0] - 0.75).abs() < 0.006, "{:?}", hlg[1]);
        // PQ 0.75 is 983 cd/m²: all but the top of HLG. It keeps its order.
        assert!(hlg[2][0] > 0.99 && hlg[7][0] < hlg[2][0] && hlg[1][0] < hlg[7][0], "{hlg:.3?}");
    }
    // Ordinary white is reference white; the monitor's own is unchanged.
    let white = || gray(w, h, 235);
    assert!((shot(white(), OutputColor::Pq, WorkingSpace::AcesCg)[3][1] - 0.5807).abs() < 0.003);
    assert!((shot(white(), OutputColor::Hlg, WorkingSpace::AcesCg)[3][1] - 0.75).abs() < 0.003);
    assert!(shot(white(), OutputColor::Rec709, WorkingSpace::AcesCg)[3][1] > 0.998);
    let sdr = shot(frame("smpte2084"), OutputColor::Rec709, WorkingSpace::AcesCg);
    assert!((0.95..1.0).contains(&sdr[1][0]) && sdr[2][0] > 0.999, "highlights roll off to white: {sdr:.3?}");
}

/// An HDR screen's picture: up to white the very numbers of the usual
/// monitor; highlights above, in order, no brighter than the screen can;
/// with no room above white, the usual picture whole.
#[test]
fn hdr_screens_show_highlights() {
    let Some((device, queue)) = gpu() else { return eprintln!("skipped: no GPU") };
    // Greys of 0.1, 0.5, 1, 2, 4 and 40 times white, as PQ.
    let light = [0.1f64, 0.5, 1.0, 2.0, 4.0, 40.0];
    let pq = |l: f64| { let p = (l * 203.0 / 10000.0).powf(0.1593017578125); ((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p)).powf(78.84375) };
    let (w, h) = (48u32, 8u32);
    let luma: Vec<u8> = (0..w * h).flat_map(|i| (((64.0 + 876.0 * pq(light[(i % w / 8) as usize])).round() as u16) << 6).to_le_bytes()).collect();
    let chroma: Vec<u8> = (0..w * h / 2).flat_map(|_| (512u16 << 6).to_le_bytes()).collect();
    let color = ColorTags { primaries: "bt2020".into(), transfer: "smpte2084".into(), matrix: "bt2020nc".into(), full_range: false };
    let hdr = Arc::new(VideoFrame { pts: Time::ZERO, duration: Time::from_seconds(1), width: w, height: h, format: PixelFormat::P010, color, data: FrameData::Cpu { planes: vec![luma, chroma], strides: vec![w as usize * 2; 2] } });
    let shot = |f: Arc<VideoFrame>, screen: Option<f32>| {
        let mut l = layer(f, 100.0, 1.0);
        l.motion.position = [w as f32 / 2.0, h as f32 / 2.0];
        let mut c = Compositor::new(&device);
        c.set_screen(screen);
        c.render(&device, &queue, &plan(w, h), &[l], (w, h), WorkingSpace::AcesCg);
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        let tex = c.output().unwrap();
        assert_eq!(tex.format(), if screen.is_some() { ve_render::WORKING_FORMAT } else { ve_render::DISPLAY_FORMAT });
        // Read back by hand: 256 bytes a row holds either format here.
        let bpp = if screen.is_some() { 8 } else { 4 };
        let row = (w * bpp).div_ceil(256) * 256;
        let buf = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (row * h) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
        let mut enc = device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(tex.as_image_copy(), wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None } }, tex.size());
        queue.submit([enc.finish()]);
        buf.map_async(wgpu::MapMode::Read, .., |r| r.unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let px = buf.get_mapped_range(..).unwrap().to_vec();
        (0..6).map(|i| {
            let at = (4 * row + (i * 8 + 4) * bpp) as usize;
            if bpp == 4 { px[at + 1] as f32 / 255.0 } else { half::f16::from_le_bytes([px[at + 2], px[at + 3]]).to_f32() }
        }).collect::<Vec<f32>>()
    };
    // What sRGB, carried on, makes of the signal.
    let shown = |v: f32| if v <= 1.0 { v.powf(2.4) } else { ((v + 0.055) / 1.055).powf(2.4) };
    let near = |a: f32, b: f32, by: f32| (a - b).abs() <= by;
    let lit: Vec<f32> = shot(hdr.clone(), Some(8.0)).into_iter().map(shown).collect();
    // To 6 times white (three quarters of 8) as it is; then rolled off.
    for (got, want) in lit.iter().zip(light).take(5) {
        assert!(near(*got, want as f32, want as f32 * 0.03 + 0.002), "{lit:?}");
    }
    assert!(lit[5] > 7.0 && lit[5] <= 8.01, "{lit:?}");
    // A screen with less room, 2 times: all in order, none past it.
    let dim: Vec<f32> = shot(hdr.clone(), Some(2.0)).into_iter().map(shown).collect();
    assert!(dim.windows(2).all(|p| p[0] < p[1]) && near(dim[2], 1.0, 0.02) && dim[5] <= 2.01, "{dim:?}");
    // Ordinary footage: the same on any screen.
    for y in [16, 60, 126, 200, 235] {
        let usual = shot(gray(w, h, y), None);
        for screen in [1.0, 2.0, 8.0] {
            let got = shot(gray(w, h, y), Some(screen));
            assert!(near(got[2], usual[2], 0.003), "luma {y} at {screen}: {} for {}", got[2], usual[2]);
        }
    }
    // And no room: HDR as the usual monitor has it.
    let (usual, none) = (shot(hdr.clone(), None), shot(hdr, Some(1.0)));
    assert!(usual.iter().zip(&none).all(|(a, b)| near(*a, *b, 0.003)), "{usual:?} {none:?}");
}
