//! Semantic colors for the full-screen interface.
//!
//! Dark color values from OpenCode's `packages/tui/src/theme/assets/opencode.json`
//! (anomalyco/opencode, revision 3281a5db1b36f04edfc0d7591135e20626672d74, MIT).

use ratatui::style::Color;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub bg: Option<Color>,
    pub fg: Color,
    pub dim: Color,
    pub rule: Color,
    pub accent: Color,
    pub title: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub tool: Color,
    pub raised: Color,
    pub element: Color,
    pub border_subtle: Color,
    pub border_active: Color,
    pub primary: Color,
    pub yellow: Color,
    pub diff_added: Color,
    pub diff_removed: Color,
    pub diff_context: Color,
}

impl Theme {
    pub const fn fixed() -> Self {
        Self {
            bg: Some(rgb(0x0a0a0a)),
            fg: rgb(0xeeeeee),
            dim: rgb(0x808080),
            rule: rgb(0x484848),
            accent: rgb(0x5c9cf5),
            title: rgb(0x9d7cd8),
            success: rgb(0x7fd88f),
            warning: rgb(0xf5a742),
            error: rgb(0xe06c75),
            tool: rgb(0x56b6c2),
            raised: rgb(0x141414),
            element: rgb(0x1e1e1e),
            border_subtle: rgb(0x3c3c3c),
            border_active: rgb(0x606060),
            primary: rgb(0xfab283),
            yellow: rgb(0xe5c07b),
            diff_added: rgb(0x4fd6be),
            diff_removed: rgb(0xc53b53),
            diff_context: rgb(0x828bb8),
        }
    }
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}
