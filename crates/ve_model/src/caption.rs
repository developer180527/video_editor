//! How a caption track looks and which language it is in.
//!
//! The look belongs to the track, not to each caption: a film's captions are
//! restyled in one go. Sizes are relative to the picture, so the same style
//! suits HD, UHD and a phone's upright video.

use serde::{Deserialize, Serialize};

/// A caption track's settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptionSettings {
    /// A language tag ("en", "pt-BR"); empty when nobody has said.
    pub language: String,
    pub style: CaptionStyle,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptionStyle {
    /// Text size in pixels, for a picture whose shorter side is 1080.
    pub size: f32,
    /// The font: a family's name (empty: the built-in one), its weight
    /// (100–900) and slant.
    pub font: String,
    pub weight: u16,
    pub italic: bool,
    /// At least bold, whatever the weight says (from before weights).
    pub bold: bool,
    /// Display-encoded RGBA, as every colour parameter is stored.
    pub color: [f32; 4],
    pub place: CaptionPlace,
    /// How far from the top or bottom edge, in percent of the height.
    pub margin: f32,
    /// The longest a line gets before it wraps, in percent of the width.
    pub width: f32,
    pub align: CaptionAlign,
    /// A box behind the text.
    pub background: Option<[f32; 4]>,
    /// An outline round the letters.
    pub outline: Option<[f32; 4]>,
    pub shadow: bool,
}

impl Default for CaptionStyle {
    fn default() -> Self {
        CaptionStyle {
            size: 50.0,
            font: String::new(),
            weight: 400,
            italic: false,
            bold: false,
            color: [1.0; 4],
            place: CaptionPlace::Bottom,
            margin: 7.0,
            width: 80.0,
            align: CaptionAlign::Center,
            background: Some([0.0, 0.0, 0.0, 0.65]),
            outline: None,
            shadow: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptionPlace {
    #[default]
    Bottom,
    Middle,
    Top,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptionAlign {
    Left,
    #[default]
    Center,
    Right,
}
