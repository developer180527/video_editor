//! Effects every clip has — Motion and Opacity on video, Volume and Panner on
//! audio — and the built-in transitions and generators. They are described
//! exactly like plugin effects (so Effect Controls, keyframing and undo treat
//! them the same). Dissolve and Dip to Black are WGSL like any plugin
//! transition; the rest the engine implements itself.

use ve_model::{PluginApi, PluginRef};

use crate::{EffectInfo, EffectKind, Implementation, ParamInfo, ParamKind};

pub const MOTION: &str = "ve.motion";
pub const OPACITY: &str = "ve.opacity";
pub const VOLUME: &str = "ve.volume";
pub const PANNER: &str = "ve.panner";
pub const DISSOLVE: &str = "ve.dissolve";
pub const DIP_TO_BLACK: &str = "ve.dip_to_black";
pub const CROSSFADE: &str = "ve.crossfade";
pub const COLOR_MATTE: &str = "ve.color";
pub const BARS: &str = "ve.bars";
pub const TITLE: &str = "ve.title";
/// A clip whose picture is everything under it, for its effects to work on.
pub const ADJUSTMENT: &str = "ve.adjustment";
/// A colour table from a file. Which one is its `lut` parameter, a key into
/// the project's (not offered as a control: it is chosen by name).
pub const LUT: &str = "ve.lut";
/// Takes the shake out of a clip, by how its camera moved: `path`, a key into
/// the project's (not offered as a control: analyzing the clip sets it). Its
/// correction goes into the clip's Motion.
pub const STABILIZE: &str = "ve.stabilize";
/// The Color panel's grade: basic correction, creative, colour wheels.
pub const GRADE: &str = "ve.grade";

/// Cross dissolve: premultiplied, scene-linear, so it is exact light mixing.
const DISSOLVE_WGSL: &str = r#"
@fragment
fn effect(i: EffectIn) -> @location(0) vec4<f32> {
    let a = textureSampleLevel(source, source_sampler, i.uv, 0.0);
    let b = textureSampleLevel(source_b, source_sampler, i.uv, 0.0);
    return mix(a, b, params.progress);
}
"#;

/// Dip to black: the first half fades out to black, the second fades in.
const DIP_WGSL: &str = r#"
@fragment
fn effect(i: EffectIn) -> @location(0) vec4<f32> {
    let p = params.progress;
    let a = textureSampleLevel(source, source_sampler, i.uv, 0.0);
    let b = textureSampleLevel(source_b, source_sampler, i.uv, 0.0);
    let black = vec4<f32>(0.0, 0.0, 0.0, max(a.a, b.a));
    if (p < 0.5) { return mix(a, black, p * 2.0); }
    return mix(black, b, p * 2.0 - 1.0);
}
"#;

/// The grade, in the linear working space. Tone works in stops around mid
/// grey (0.18), so the controls feel the same on dark and bright shots;
/// the wheels push the shadows, midtones and highlights towards a hue.
/// Parameter order is the `params.values` index.
const GRADE_WGSL: &str = r#"
fn grade_luma(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.2722287, 0.6740818, 0.0536895));
}
// A wheel's puck (x right, y up) as a colour offset with zero luma.
fn grade_wheel(w: vec2<f32>) -> vec3<f32> {
    let rgb = vec3<f32>(1.402 * w.y, -0.344136 * w.x - 0.714136 * w.y, 1.772 * w.x);
    return rgb - vec3<f32>(grade_luma(rgb));
}
@fragment
fn effect(i: EffectIn) -> @location(0) vec4<f32> {
    let s = textureSampleLevel(source, source_sampler, i.uv, 0.0);
    let a = s.a;
    if (a <= 0.0) { return s; }
    var c = max(s.rgb / a, vec3<f32>(0.0));
    let v = params.values;
    // White balance: warm/cool along blue-amber, tint along green-magenta.
    let temp = v[0].x / 100.0;
    let tint = v[1].x / 100.0;
    c = c * vec3<f32>(1.0 + 0.3 * temp, 1.0 - 0.3 * tint, 1.0 - 0.3 * temp);
    // Exposure, in stops.
    c = c * exp2(v[2].x);
    // Tone, in stops from mid grey.
    let y0 = max(grade_luma(c), 1e-6);
    var st = log2(y0 / 0.18);
    st = st * (1.0 + v[3].x / 100.0);
    st = st + v[4].x / 100.0 * 1.5 * smoothstep(-0.5, 2.5, st);
    st = st + v[5].x / 100.0 * 1.5 * (1.0 - smoothstep(-4.0, 0.5, st));
    st = st + v[6].x / 100.0 * 1.0 * smoothstep(1.0, 3.5, st);
    st = st + v[7].x / 100.0 * 1.0 * (1.0 - smoothstep(-6.0, -2.5, st));
    c = c * (0.18 * exp2(st) / y0);
    // Wheels: lift the shadows, bend the midtones, scale the highlights.
    let y = clamp(grade_luma(c), 0.0, 1.0);
    let lift = (grade_wheel(v[10].xy) * 0.1 + vec3<f32>(v[11].x * 0.1)) * (1.0 - y);
    c = max(c + lift, vec3<f32>(0.0));
    let gamma = vec3<f32>(1.0) + grade_wheel(v[12].xy) * 0.5 + vec3<f32>(v[13].x * 0.5);
    c = pow(c, vec3<f32>(1.0) / max(gamma, vec3<f32>(0.05)));
    c = c * (vec3<f32>(1.0) + grade_wheel(v[14].xy) * 0.5 + vec3<f32>(v[15].x * 0.5));
    // Saturation, and vibrance: more on what is muted than what is vivid.
    let l = grade_luma(c);
    let hi = max(c.r, max(c.g, c.b));
    let lo = min(c.r, min(c.g, c.b));
    let chroma = select(0.0, (hi - lo) / hi, hi > 1e-6);
    let sat = v[8].x / 100.0 * (1.0 + v[9].x / 100.0 * (1.0 - chroma));
    c = max(vec3<f32>(l) + (c - vec3<f32>(l)) * sat, vec3<f32>(0.0));
    return vec4<f32>(c * a, a);
}
"#;

/// A colour table, looked up in display colours (Rec.709, gamma 2.4) — which
/// for log footage are the camera's own code values, so both creative looks
/// and camera conversions get what they were made for. The table is
/// `source_b`: a cube's blue slices side by side, or three curves in a row.
/// `values`: 0 the amount; 1 the size, and whether it is curves; 2 and 3 the
/// domain; 4–6 the working space to Rec.709, by columns; 7–9 the way back.
const LUT_WGSL: &str = r#"
fn lut_entry(p: vec3<i32>, n: i32) -> vec3<f32> {
    return textureLoad(source_b, vec2<i32>(p.z * n + p.x, p.y), 0).rgb;
}
// Tetrahedral: greys mix only greys, so a neutral ramp stays neutral.
fn lut_cube(x: vec3<f32>, n: i32) -> vec3<f32> {
    let s = x * f32(n - 1);
    let a = min(vec3<i32>(s), vec3<i32>(n - 2));
    let f = s - vec3<f32>(a);
    let lo = lut_entry(a, n);
    let hi = lut_entry(a + vec3<i32>(1), n);
    // From one corner to the other along the largest fraction first.
    var first = vec3<i32>(0, 0, 1);
    if (f.r >= f.g && f.r >= f.b) { first = vec3<i32>(1, 0, 0); } else if (f.g >= f.b) { first = vec3<i32>(0, 1, 0); }
    var last = vec3<i32>(1, 0, 0);
    if (f.b <= f.r && f.b <= f.g) { last = vec3<i32>(0, 0, 1); } else if (f.g <= f.r) { last = vec3<i32>(0, 1, 0); }
    let m1 = lut_entry(a + first, n);
    let m2 = lut_entry(a + vec3<i32>(1) - last, n);
    let big = max(f.r, max(f.g, f.b));
    let small = min(f.r, min(f.g, f.b));
    let mid = f.r + f.g + f.b - big - small;
    return lo * (1.0 - big) + m1 * (big - mid) + m2 * (mid - small) + hi * small;
}
fn lut_curve(x: vec3<f32>, n: i32) -> vec3<f32> {
    let s = x * f32(n - 1);
    let a = min(vec3<i32>(s), vec3<i32>(n - 2));
    let f = s - vec3<f32>(a);
    let e = vec3<i32>(1);
    let b = a + e;
    let lo = vec3<f32>(textureLoad(source_b, vec2<i32>(a.r, 0), 0).r, textureLoad(source_b, vec2<i32>(a.g, 0), 0).g, textureLoad(source_b, vec2<i32>(a.b, 0), 0).b);
    let hi = vec3<f32>(textureLoad(source_b, vec2<i32>(b.r, 0), 0).r, textureLoad(source_b, vec2<i32>(b.g, 0), 0).g, textureLoad(source_b, vec2<i32>(b.b, 0), 0).b);
    return mix(lo, hi, f);
}
@fragment
fn effect(i: EffectIn) -> @location(0) vec4<f32> {
    let s = textureSampleLevel(source, source_sampler, i.uv, 0.0);
    if (s.a <= 0.0) { return s; }
    let v = params.values;
    let c = s.rgb / s.a;
    let to_display = mat3x3<f32>(v[4].xyz, v[5].xyz, v[6].xyz);
    let to_working = mat3x3<f32>(v[7].xyz, v[8].xyz, v[9].xyz);
    let encoded = pow(max(to_display * c, vec3<f32>(0.0)), vec3<f32>(1.0 / 2.4));
    let x = clamp((encoded - v[2].rgb) / (v[3].rgb - v[2].rgb), vec3<f32>(0.0), vec3<f32>(1.0));
    let n = i32(v[1].x);
    var y = vec3<f32>(0.0);
    if (v[1].y > 0.5) { y = lut_curve(x, n); } else { y = lut_cube(x, n); }
    let looked = to_working * pow(max(y, vec3<f32>(0.0)), vec3<f32>(2.4));
    return vec4<f32>(mix(c, looked, clamp(v[0].x / 100.0, 0.0, 1.0)) * s.a, s.a);
}
"#;

pub fn plugin_ref(id: &str) -> PluginRef {
    PluginRef { api: PluginApi::Builtin, id: id.into(), major_version: 1 }
}

fn p(id: &str, label: &str, kind: ParamKind, min: f64, max: f64, default: [f64; 4]) -> ParamInfo {
    ParamInfo { id: id.into(), label: label.into(), kind, min, max, default, animatable: true }
}

fn info(id: &str, name: &str, category: &str, params: Vec<ParamInfo>) -> EffectInfo {
    EffectInfo {
        plugin: plugin_ref(id),
        name: name.into(),
        category: category.into(),
        kind: EffectKind::Filter,
        params,
        wgsl: None,
        implementation: Implementation::Intrinsic,
        reads_levels: false,
    }
}

fn transition(id: &str, name: &str, category: &str, wgsl: Option<&str>) -> EffectInfo {
    EffectInfo {
        kind: EffectKind::Transition,
        wgsl: wgsl.map(String::from),
        implementation: if wgsl.is_some() { Implementation::ShaderOnly } else { Implementation::Intrinsic },
        reads_levels: wgsl.is_some_and(crate::wgsl::reads_lower_levels),
        ..info(id, name, category, vec![])
    }
}

fn audio(id: &str, name: &str, category: &str, params: Vec<ParamInfo>) -> EffectInfo {
    EffectInfo { kind: EffectKind::AudioFilter, implementation: Implementation::Mixer, ..info(id, name, category, params) }
}

fn generator(id: &str, name: &str, params: Vec<ParamInfo>) -> EffectInfo {
    EffectInfo { kind: EffectKind::Generator, ..info(id, name, "Generators", params) }
}

/// The intrinsic effects. Position and Anchor Point defaults are filled in
/// per clip from the sequence and source sizes when a clip is made.
pub fn all() -> Vec<EffectInfo> {
    use ParamKind::*;
    let inf = f64::INFINITY;
    vec![
        info(MOTION, "Motion", "Intrinsic", vec![
            p("position", "Position", Vec2, -inf, inf, [960.0, 540.0, 0.0, 0.0]),
            p("scale", "Scale", Float, 0.0, 10000.0, [100.0, 0.0, 0.0, 0.0]),
            p("rotation", "Rotation", Float, -inf, inf, [0.0; 4]),
            p("anchor", "Anchor Point", Vec2, -inf, inf, [960.0, 540.0, 0.0, 0.0]),
            p("anti_flicker", "Anti-flicker Filter", Float, 0.0, 1.0, [0.0; 4]),
            p("crop_left", "Crop Left", Float, 0.0, 100.0, [0.0; 4]),
            p("crop_top", "Crop Top", Float, 0.0, 100.0, [0.0; 4]),
            p("crop_right", "Crop Right", Float, 0.0, 100.0, [0.0; 4]),
            p("crop_bottom", "Crop Bottom", Float, 0.0, 100.0, [0.0; 4]),
        ]),
        info(OPACITY, "Opacity", "Intrinsic", vec![
            p("opacity", "Opacity", Float, 0.0, 100.0, [100.0, 0.0, 0.0, 0.0]),
            ParamInfo {
                animatable: false,
                ..p("blend", "Blend Mode", Choice(["Normal", "Multiply", "Screen", "Add", "Overlay"].map(String::from).to_vec()), 0.0, 4.0, [0.0; 4])
            },
        ]),
        info(VOLUME, "Volume", "Intrinsic", vec![p("level", "Level", Float, -96.0, 15.0, [0.0; 4])]),
        info(PANNER, "Panner", "Intrinsic", vec![p("balance", "Balance", Float, -100.0, 100.0, [0.0; 4])]),
        // Audio effects, run by the mixer on a clip's sound before its Volume
        // and Panner (ve_media::audio_fx; ids and parameters must agree).
        audio("ve.audio.gain", "Gain", "Amplitude and Compression", vec![p("gain", "Gain (dB)", Float, -48.0, 24.0, [0.0; 4])]),
        audio("ve.audio.compressor", "Dynamics Compressor", "Amplitude and Compression", vec![
            p("threshold", "Threshold (dB)", Float, -60.0, 0.0, [-18.0, 0.0, 0.0, 0.0]),
            p("ratio", "Ratio", Float, 1.0, 20.0, [4.0, 0.0, 0.0, 0.0]),
            p("attack", "Attack (ms)", Float, 0.1, 200.0, [10.0, 0.0, 0.0, 0.0]),
            p("release", "Release (ms)", Float, 10.0, 2000.0, [150.0, 0.0, 0.0, 0.0]),
            p("makeup", "Makeup Gain (dB)", Float, 0.0, 24.0, [0.0; 4]),
        ]),
        audio("ve.audio.limiter", "Hard Limiter", "Amplitude and Compression", vec![
            p("ceiling", "Ceiling (dB)", Float, -24.0, 0.0, [-1.0, 0.0, 0.0, 0.0]),
            p("release", "Release (ms)", Float, 1.0, 1000.0, [50.0, 0.0, 0.0, 0.0]),
        ]),
        audio("ve.audio.gate", "Noise Gate", "Amplitude and Compression", vec![
            p("threshold", "Threshold (dB)", Float, -80.0, 0.0, [-50.0, 0.0, 0.0, 0.0]),
            p("attack", "Attack (ms)", Float, 0.1, 100.0, [1.0, 0.0, 0.0, 0.0]),
            p("release", "Release (ms)", Float, 5.0, 2000.0, [100.0, 0.0, 0.0, 0.0]),
        ]),
        audio("ve.audio.eq", "Simple EQ", "Filter and EQ", vec![
            p("low_freq", "Low Frequency (Hz)", Float, 20.0, 1000.0, [100.0, 0.0, 0.0, 0.0]),
            p("low_gain", "Low Gain (dB)", Float, -24.0, 24.0, [0.0; 4]),
            p("mid_freq", "Mid Frequency (Hz)", Float, 100.0, 10000.0, [1000.0, 0.0, 0.0, 0.0]),
            p("mid_gain", "Mid Gain (dB)", Float, -24.0, 24.0, [0.0; 4]),
            p("mid_q", "Mid Q", Float, 0.1, 10.0, [1.0, 0.0, 0.0, 0.0]),
            p("high_freq", "High Frequency (Hz)", Float, 1000.0, 20000.0, [8000.0, 0.0, 0.0, 0.0]),
            p("high_gain", "High Gain (dB)", Float, -24.0, 24.0, [0.0; 4]),
        ]),
        audio("ve.audio.highpass", "Highpass", "Filter and EQ", vec![p("cutoff", "Cutoff (Hz)", Float, 20.0, 5000.0, [80.0, 0.0, 0.0, 0.0])]),
        audio("ve.audio.lowpass", "Lowpass", "Filter and EQ", vec![p("cutoff", "Cutoff (Hz)", Float, 200.0, 20000.0, [12000.0, 0.0, 0.0, 0.0])]),
        audio("ve.audio.delay", "Delay", "Delay and Echo", vec![
            p("time", "Delay (ms)", Float, 1.0, 2000.0, [250.0, 0.0, 0.0, 0.0]),
            p("feedback", "Feedback (%)", Float, 0.0, 95.0, [30.0, 0.0, 0.0, 0.0]),
            p("mix", "Mix (%)", Float, 0.0, 100.0, [25.0, 0.0, 0.0, 0.0]),
        ]),
        audio("ve.audio.reverb", "Reverb", "Reverb", vec![
            p("size", "Room Size (%)", Float, 0.0, 100.0, [50.0, 0.0, 0.0, 0.0]),
            p("damping", "Damping (%)", Float, 0.0, 100.0, [50.0, 0.0, 0.0, 0.0]),
            p("mix", "Mix (%)", Float, 0.0, 100.0, [25.0, 0.0, 0.0, 0.0]),
        ]),
        audio("ve.audio.channels", "Channels", "Stereo Imagery", vec![ParamInfo {
            animatable: false,
            ..p("mode", "Mode", Choice(["Swap Channels", "Fill Left with Right", "Fill Right with Left", "Invert Polarity", "Mono (Sum)"].map(String::from).to_vec()), 0.0, 4.0, [0.0; 4])
        }]),
        transition(DISSOLVE, "Cross Dissolve", "Dissolve", Some(DISSOLVE_WGSL)),
        transition(DIP_TO_BLACK, "Dip to Black", "Dissolve", Some(DIP_WGSL)),
        // Audio: equal power, done by the mixer.
        transition(CROSSFADE, "Constant Power", "Crossfade", None),
        // Colours are display-referred (what a colour picker shows); the
        // generators draw in display space, so their pictures take the same
        // colour path as footage.
        EffectInfo {
            implementation: Implementation::ShaderOnly,
            wgsl: Some(GRADE_WGSL.into()),
            reads_levels: crate::wgsl::reads_lower_levels(GRADE_WGSL),
            ..info(GRADE, "Lumetri Color", "Color Correction", vec![
                p("temperature", "Temperature", Float, -100.0, 100.0, [0.0; 4]),
                p("tint", "Tint", Float, -100.0, 100.0, [0.0; 4]),
                p("exposure", "Exposure", Float, -5.0, 5.0, [0.0; 4]),
                p("contrast", "Contrast", Float, -100.0, 100.0, [0.0; 4]),
                p("highlights", "Highlights", Float, -100.0, 100.0, [0.0; 4]),
                p("shadows", "Shadows", Float, -100.0, 100.0, [0.0; 4]),
                p("whites", "Whites", Float, -100.0, 100.0, [0.0; 4]),
                p("blacks", "Blacks", Float, -100.0, 100.0, [0.0; 4]),
                p("saturation", "Saturation", Float, 0.0, 200.0, [100.0, 0.0, 0.0, 0.0]),
                p("vibrance", "Vibrance", Float, -100.0, 100.0, [0.0; 4]),
                p("lift", "Shadows Color", Vec2, -1.0, 1.0, [0.0; 4]),
                p("lift_level", "Shadows Level", Float, -1.0, 1.0, [0.0; 4]),
                p("gamma", "Midtones Color", Vec2, -1.0, 1.0, [0.0; 4]),
                p("gamma_level", "Midtones Level", Float, -1.0, 1.0, [0.0; 4]),
                p("gain", "Highlights Color", Vec2, -1.0, 1.0, [0.0; 4]),
                p("gain_level", "Highlights Level", Float, -1.0, 1.0, [0.0; 4]),
            ])
        },
        EffectInfo {
            implementation: Implementation::ShaderOnly,
            wgsl: Some(LUT_WGSL.into()),
            ..info(LUT, "LUT", "Color Correction", vec![p("intensity", "Intensity", Float, 0.0, 100.0, [100.0, 0.0, 0.0, 0.0])])
        },
        info(STABILIZE, "Stabilizer", "Distort", {
            let fixed = |p: ParamInfo| ParamInfo { animatable: false, ..p };
            let choice = |id: &str, label: &str, of: &[&str], d: f64| p(id, label, Choice(of.iter().map(|s| s.to_string()).collect()), 0.0, of.len() as f64 - 1.0, [d, 0.0, 0.0, 0.0]);
            vec![
                fixed(choice("result", "Result", &["Smooth Motion", "No Motion"], 0.0)),
                fixed(p("smoothness", "Smoothness", Float, 0.0, 100.0, [50.0, 0.0, 0.0, 0.0])),
                fixed(choice("method", "Method", &["Position", "Position, Rotation", "Position, Scale, Rotation"], 2.0)),
                fixed(choice("framing", "Framing", &["Zoom to Hide Edges", "Show Edges"], 0.0)),
                fixed(p("max_zoom", "Maximum Zoom", Float, 100.0, 400.0, [150.0, 0.0, 0.0, 0.0])),
            ]
        }),
        generator(ADJUSTMENT, "Adjustment Layer", vec![]),
        generator(COLOR_MATTE, "Color Matte", vec![p("color", "Color", Color, 0.0, 1.0, [0.5, 0.5, 0.5, 1.0])]),
        generator(BARS, "Bars", vec![]),
        generator(TITLE, "Title", vec![
            ParamInfo { animatable: false, ..p("text", "Text", Text("Title".into()), 0.0, 0.0, [0.0; 4]) },
            ParamInfo { animatable: false, ..p("font", "Font", Text("Inter".into()), 0.0, 0.0, [0.0; 4]) },
            p("weight", "Weight", Float, 100.0, 900.0, [400.0, 0.0, 0.0, 0.0]),
            ParamInfo { animatable: false, ..p("italic", "Italic", Bool, 0.0, 1.0, [0.0; 4]) },
            p("size", "Size", Float, 1.0, 1000.0, [96.0, 0.0, 0.0, 0.0]),
            p("color", "Color", Color, 0.0, 1.0, [1.0; 4]),
            p("position", "Position", Vec2, -inf, inf, [960.0, 540.0, 0.0, 0.0]),
            ParamInfo {
                animatable: false,
                ..p("align", "Alignment", Choice(["Left", "Center", "Right"].map(String::from).to_vec()), 0.0, 2.0, [1.0, 0.0, 0.0, 0.0])
            },
            p("tracking", "Tracking", Float, -100.0, 500.0, [0.0; 4]),
            p("leading", "Leading", Float, 50.0, 300.0, [100.0, 0.0, 0.0, 0.0]),
            ParamInfo { animatable: false, ..p("bold", "Bold", Bool, 0.0, 1.0, [0.0; 4]) },
            ParamInfo { animatable: false, ..p("stroke", "Stroke", Bool, 0.0, 1.0, [0.0; 4]) },
            p("stroke_color", "Stroke Color", Color, 0.0, 1.0, [0.0, 0.0, 0.0, 1.0]),
            p("stroke_width", "Stroke Width", Float, 0.0, 50.0, [4.0, 0.0, 0.0, 0.0]),
            ParamInfo { animatable: false, ..p("box", "Background", Bool, 0.0, 1.0, [0.0; 4]) },
            p("box_color", "Background Color", Color, 0.0, 1.0, [0.0, 0.0, 0.0, 0.6]),
            p("box_padding", "Background Padding", Float, 0.0, 300.0, [24.0, 0.0, 0.0, 0.0]),
            ParamInfo { animatable: false, ..p("shadow", "Shadow", Bool, 0.0, 1.0, [0.0; 4]) },
            p("shadow_color", "Shadow Color", Color, 0.0, 1.0, [0.0, 0.0, 0.0, 0.75]),
            p("shadow_distance", "Shadow Distance", Float, 0.0, 200.0, [6.0, 0.0, 0.0, 0.0]),
            p("shadow_softness", "Shadow Softness", Float, 0.0, 100.0, [4.0, 0.0, 0.0, 0.0]),
        ]),
    ]
}
