//! What a caption track shows: its caption at a time, as a title in the
//! track's style, laid over the picture like any other layer. So captions
//! look the same in the monitor, in a nest and burnt into an export.

use std::sync::Arc;

use ve_model::*;
use ve_time::Time;

use crate::generate::{title_bounds, TitleStyle};
use crate::{Layer, ResolvedEffect};

/// The generator that draws captions: the built-in titles'.
const TITLE: &str = "ve.title";

/// The captions of `tracks` at `t`. Two at the same place (one film in two
/// languages) are stacked, not drawn over each other: the first nearest the
/// edge.
pub(crate) fn layers<'a>(tracks: impl Iterator<Item = &'a Arc<Track>>, t: Time, size: (u32, u32)) -> Vec<Layer> {
    let mut out: Vec<Layer> = tracks.filter_map(|tr| layer(tr, t, size)).collect();
    if out.len() < 2 {
        return out;
    }
    // By place (what `valign` says), how much of it is taken.
    let mut taken = [0.0f64; 3];
    for l in &mut out {
        let p = &mut l.effects[0].params;
        let style = TitleStyle::from_params(p);
        let pad = style.boxed.map_or(0.0, |(_, p)| p);
        let height = (title_bounds(&style, size)[3] + 2.0 * pad + style.size * 0.15) as f64;
        let slot = &mut taken[style.valign.min(2) as usize];
        if let Some((_, Value::Vec2([_, y]))) = p.iter_mut().find(|(k, _)| k == "position") {
            // Up from the foot of the picture; down from its top or middle.
            *y += if style.valign == 1 { -*slot } else { *slot };
        }
        *slot += height;
    }
    out
}

fn layer(track: &Track, t: Time, size: (u32, u32)) -> Option<Layer> {
    let c: &Arc<Clip> = track.clip_at(t).filter(|c| c.enabled)?;
    let ClipSource::Caption { text, place } = &c.source else { return None };
    if text.trim().is_empty() {
        return None;
    }
    let default = CaptionSettings::default();
    let settings = track.captions.as_deref().unwrap_or(&default);
    let plugin = PluginRef { api: PluginApi::Builtin, id: TITLE.into(), major_version: 1 };
    Some(Layer {
        track: track.id,
        clip: c.id,
        source: ClipSource::Generator { plugin: plugin.clone() },
        source_time: Time::ZERO,
        clip_time: t - c.timeline_start,
        effects: vec![ResolvedEffect { plugin, params: caption_params(text, *place, settings, size), masks: Default::default() }],
        transition: None,
    })
}

/// The title parameters that draw `text` in a track's look on a picture
/// `size` big.
pub fn caption_params(text: &str, place: Option<CaptionPlace>, settings: &CaptionSettings, size: (u32, u32)) -> Vec<(String, Value)> {
    let style = &settings.style;
    let (w, h) = (size.0 as f64, size.1 as f64);
    // The shorter side, so upright video gets text that fits its width.
    let k = w.min(h) / 1080.0;
    let text_size = (style.size.clamp(4.0, 400.0) as f64) * k;
    let width = style.width.clamp(10.0, 100.0) as f64 / 100.0 * w;
    let margin = style.margin.clamp(0.0, 45.0) as f64 / 100.0 * h;
    let (y, valign) = match place.unwrap_or(style.place) {
        CaptionPlace::Bottom => (h - margin, 1),
        CaptionPlace::Middle => (h / 2.0, 0),
        CaptionPlace::Top => (margin, 2),
    };
    let (x, align) = match style.align {
        CaptionAlign::Left => ((w - width) / 2.0, 0),
        CaptionAlign::Center => (w / 2.0, 1),
        CaptionAlign::Right => ((w + width) / 2.0, 2),
    };
    let mut p = vec![
        ("text", Value::Text(text.trim().into())),
        ("size", Value::Float(text_size)),
        ("color", Value::Color(style.color)),
        ("font", Value::Text(style.font.clone())),
        ("weight", Value::Int(style.weight as i64)),
        ("bold", Value::Bool(style.bold)),
        ("italic", Value::Bool(style.italic)),
        ("language", Value::Text(settings.language.clone())),
        ("position", Value::Vec2([x, y])),
        ("align", Value::Choice(align)),
        ("valign", Value::Choice(valign)),
        ("wrap", Value::Float(width)),
        ("shadow", Value::Bool(style.shadow)),
        ("shadow_distance", Value::Float(text_size * 0.08)),
        ("shadow_softness", Value::Float(text_size * 0.05)),
    ];
    if let Some(c) = style.background {
        p.extend([("box", Value::Bool(true)), ("box_color", Value::Color(c)), ("box_padding", Value::Float(text_size * 0.24))]);
    }
    if let Some(c) = style.outline {
        p.extend([("stroke", Value::Bool(true)), ("stroke_color", Value::Color(c)), ("stroke_width", Value::Float(text_size * 0.07))]);
    }
    p.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{evaluate, Quality};
    use ve_time::TimeRange;

    fn sequence(text: &str, format: SequenceFormat) -> Sequence {
        let mut t = Track::new(TrackKind::Caption, "C1");
        t.clips.push_back(Arc::new(Clip {
            id: ClipId::new(),
            name: "Caption".into(),
            source: ClipSource::Caption { text: text.into(), place: None },
            source_range: TimeRange::new(Time::ZERO, Time::from_seconds(2)),
            timeline_start: Time::from_seconds(1),
            enabled: true,
            link: None,
            effects: Default::default(),
            retime: Default::default(),
            transition_in: None,
            transition_out: None,
            channels: Vec::new(),
        }));
        Sequence::new("s", format, [t, Track::new(TrackKind::Video, "V1")])
    }

    fn bounds(text: &str, place: Option<CaptionPlace>, style: &CaptionSettings, size: (u32, u32)) -> [f32; 4] {
        title_bounds(&TitleStyle::from_params(&caption_params(text, place, style, size)), size)
    }

    #[test]
    fn shown_while_it_lasts_and_the_track_is_on() {
        let mut s = sequence("Hello", SequenceFormat::default());
        let shown = |s: &Sequence, ms: i64| evaluate(s, Time::from_seconds_f64(ms as f64 / 1000.0), Quality::FULL).layers.len();
        assert_eq!([shown(&s, 999), shown(&s, 1000), shown(&s, 2999), shown(&s, 3000)], [0, 1, 1, 0]);
        Arc::make_mut(&mut s.tracks[0]).enabled = false;
        assert_eq!(shown(&s, 1500), 0);
        assert_eq!(shown(&sequence(" \n", SequenceFormat::default()), 1500), 0, "nothing to say");
    }

    #[test]
    fn two_languages_are_stacked() {
        let mut s = sequence("One\nand two", SequenceFormat::default());
        for text in ["Uno", "Eins"] {
            s.tracks.push_back(sequence(text, SequenceFormat::default()).tracks[0].clone());
        }
        let plan = evaluate(&s, Time::from_seconds(2), Quality::FULL);
        let boxes: Vec<[f32; 4]> = plan
            .layers
            .iter()
            .map(|l| {
                let st = TitleStyle::from_params(&l.effects[0].params);
                let (b, pad) = (title_bounds(&st, (1920, 1080)), st.boxed.unwrap().1);
                [b[0], b[1] - pad, b[2], b[3] + 2.0 * pad]
            })
            .collect();
        assert_eq!(boxes.len(), 3);
        for w in boxes.windows(2) {
            assert!(w[1][1] + w[1][3] < w[0][1], "each clear above the one before: {boxes:?}");
        }
    }

    #[test]
    fn placed_and_wrapped_within_the_picture() {
        let style = CaptionSettings::default();
        let long = "The quick brown fox jumps over the lazy dog, and then it does the very same thing all over again for the camera";
        for size in [(1920, 1080), (3840, 2160), (1080, 1920), (640, 480)] {
            let (w, h) = (size.0 as f32, size.1 as f32);
            let one = bounds("Hi", None, &style, size);
            let b = bounds(long, None, &style, size);
            assert!(b[2] <= w * 0.8 + 0.5 && b[0] >= w * 0.1 - 0.5, "{size:?}: {b:?}");
            assert!(b[3] > one[3] * 1.5, "{size:?}: on more than one line");
            // The foot of the text stays put however many lines there are.
            for x in [one, b] {
                assert!((x[1] + x[3] - h * 0.93).abs() < 1.0, "{size:?}: {x:?}");
            }
            let top = bounds("Hi", Some(CaptionPlace::Top), &style, size);
            assert!((top[1] - h * 0.07).abs() < 1.0);
        }
        // The same share of the picture in HD and UHD.
        let (hd, uhd) = (bounds("Hi", None, &style, (1920, 1080)), bounds("Hi", None, &style, (3840, 2160)));
        assert!((uhd[3] / hd[3] - 2.0).abs() < 0.02);
    }
}
