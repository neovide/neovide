use std::sync::Arc;

use skia_safe::Color4f;

use crate::renderer::animation_utils::lerp;

const DIM_ALPHA: f32 = 0.6;

#[derive(Debug, Clone, PartialEq)]
pub struct Colors {
    /// Foreground color.
    pub foreground: Option<Color4f>,
    /// Background color.
    pub background: Option<Color4f>,
    /// Color to use for various underlines, when present.
    pub special: Option<Color4f>,
}

impl Colors {
    pub fn new(
        foreground: Option<Color4f>,
        background: Option<Color4f>,
        special: Option<Color4f>,
    ) -> Self {
        Self { foreground, background, special }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum UnderlineStyle {
    Underline,
    UnderDouble,
    UnderDash,
    UnderDot,
    UnderCurl,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    pub colors: Colors,
    /// Reverse video, i.e. switch foreground and background colors.
    pub reverse: bool,
    /// Italic text.
    pub italic: bool,
    /// Bold text.
    pub bold: bool,
    /// Dim text.
    pub dim: bool,
    /// Struck through text.
    pub strikethrough: bool,
    /// Blend level (0-100).
    pub blend: u8,
    pub underline: Option<UnderlineStyle>,
    /// Hyperlink, from OSC 8 or an extmark.
    pub url: Option<Arc<str>>,
}

impl Style {
    pub fn new(colors: Colors) -> Self {
        Self {
            colors,
            reverse: false,
            italic: false,
            bold: false,
            dim: false,
            strikethrough: false,
            blend: 0,
            underline: None,
            url: None,
        }
    }

    pub fn foreground(&self, default_colors: &Colors) -> Color4f {
        let foreground = if self.reverse {
            self.colors.background.unwrap_or_else(|| default_colors.background.unwrap())
        } else {
            self.colors.foreground.unwrap_or_else(|| default_colors.foreground.unwrap())
        };

        if !self.dim {
            return foreground;
        }

        let background = self.background(default_colors);
        Color4f::new(
            lerp(background.r, foreground.r, DIM_ALPHA),
            lerp(background.g, foreground.g, DIM_ALPHA),
            lerp(background.b, foreground.b, DIM_ALPHA),
            foreground.a,
        )
    }

    pub fn background(&self, default_colors: &Colors) -> Color4f {
        if self.reverse {
            self.colors.foreground.unwrap_or_else(|| default_colors.foreground.unwrap())
        } else {
            self.colors.background.unwrap_or_else(|| default_colors.background.unwrap())
        }
    }

    pub fn special(&self, default_colors: &Colors) -> Color4f {
        self.colors.special.unwrap_or_else(|| self.foreground(default_colors))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLORS: Colors = Colors {
        foreground: Some(Color4f::new(0.1, 0.1, 0.1, 0.1)),
        background: Some(Color4f::new(0.2, 0.1, 0.1, 0.1)),
        special: Some(Color4f::new(0.3, 0.1, 0.1, 0.1)),
    };

    const DEFAULT_COLORS: Colors = Colors {
        foreground: Some(Color4f::new(0.1, 0.2, 0.1, 0.1)),
        background: Some(Color4f::new(0.2, 0.2, 0.1, 0.1)),
        special: Some(Color4f::new(0.3, 0.2, 0.1, 0.1)),
    };

    #[test]
    fn test_foreground() {
        let mut style = Style::new(COLORS);

        assert_eq!(style.foreground(&DEFAULT_COLORS), COLORS.foreground.unwrap());
        style.colors.foreground = None;
        assert_eq!(style.foreground(&DEFAULT_COLORS), DEFAULT_COLORS.foreground.unwrap());
    }

    #[test]
    fn test_foreground_reverse() {
        let mut style = Style::new(COLORS);
        style.reverse = true;

        assert_eq!(style.foreground(&DEFAULT_COLORS), COLORS.background.unwrap());
        style.colors.background = None;
        assert_eq!(style.foreground(&DEFAULT_COLORS), DEFAULT_COLORS.background.unwrap());
    }

    #[test]
    fn test_foreground_dim() {
        let mut style = Style::new(COLORS);
        style.dim = true;

        assert_eq!(
            style.foreground(&DEFAULT_COLORS),
            Color4f::new(lerp(0.2, 0.1, DIM_ALPHA), 0.1, 0.1, 0.1)
        );
    }

    #[test]
    fn test_background() {
        let mut style = Style::new(COLORS);

        assert_eq!(style.background(&DEFAULT_COLORS), COLORS.background.unwrap());
        style.colors.background = None;
        assert_eq!(style.background(&DEFAULT_COLORS), DEFAULT_COLORS.background.unwrap());
    }

    #[test]
    fn test_background_reverse() {
        let mut style = Style::new(COLORS);
        style.reverse = true;

        assert_eq!(style.background(&DEFAULT_COLORS), COLORS.foreground.unwrap());
        style.colors.foreground = None;
        assert_eq!(style.background(&DEFAULT_COLORS), DEFAULT_COLORS.foreground.unwrap());
    }

    #[test]
    fn test_special() {
        let mut style = Style::new(COLORS);

        assert_eq!(style.special(&DEFAULT_COLORS), COLORS.special.unwrap());
        style.colors.special = None;
        assert_eq!(style.special(&DEFAULT_COLORS), style.foreground(&DEFAULT_COLORS),);
    }
}
