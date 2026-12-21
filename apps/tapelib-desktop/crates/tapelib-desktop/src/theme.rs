//! Design tokens and reusable UI primitives for `tapelib-desktop`.
//!
//! Refactoring UI constraint brief:
//! - Palette: warm neutral dark studio canvas (matching tapelib web's dark palette & NLE UIs)
//!   - Canvas: `#161615`, Panel: `#1f1f1d`, Elevated: `#282825`, Border: `#33332f`
//!   - Text (3 stops): Primary `#ecebe6`, Secondary `#a3a29b`, Tertiary `#73726c`
//!   - Accent: `#3b73a8` (primary button fill + `#ffffff` ink), `#8ab4e0` (links / active tab ink)
//!   - Protection semantics: None `#b3261e`, Ingested `#b86e00`, TravelSafe `#8a6d00`,
//!     SafeToFormat `#2e7d32`, Archived `#1b5e20`
//! - Typography: 2 weights (Normal 400, Semibold 600), sizes 11 / 13 / 14 / 16 / 20px
//! - Spacing scale: 4 / 8 / 12 / 16 / 24px (group spacing >= 24px > intra-group 8–12px)
//! - Action hierarchy: one primary filled accent button per view, outlined secondary, ghost tertiary.

use gpui::{
    AnyElement, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Rgba,
    SharedString, Styled as _, div, px, rgb,
};
use tapelib_core::protection::Level;

// Surface tokens
pub const BG_CANVAS: u32 = 0x161615;
pub const BG_PANEL: u32 = 0x1f1f1d;
pub const BG_ELEVATED: u32 = 0x282825;
pub const BG_HOVER: u32 = 0x2f2f2b;
pub const BG_INPUT: u32 = 0x141413;

// Border tokens
pub const BORDER_SUBTLE: u32 = 0x2c2c28;
pub const BORDER_DEFAULT: u32 = 0x383833;
pub const BORDER_ACCENT: u32 = 0x5c8ec2;

// Text tokens (3 stops max)
pub const INK_PRIMARY: u32 = 0xecebe6;
pub const INK_SECONDARY: u32 = 0xa3a29b;
pub const INK_TERTIARY: u32 = 0x73726c;

// Accent & semantic tokens
pub const ACCENT_FILL: u32 = 0x2f5d8a;
pub const ACCENT_FILL_HOVER: u32 = 0x3a6fa3;
pub const ACCENT_INK: u32 = 0x8ab4e0;
pub const WHITE: u32 = 0xffffff;

pub const LEVEL_NONE: u32 = 0xb3261e;
pub const LEVEL_INGESTED: u32 = 0xb86e00;
pub const LEVEL_TRAVEL: u32 = 0x8a6d00;
pub const LEVEL_SAFE: u32 = 0x2e7d32;
pub const LEVEL_ARCHIVED: u32 = 0x1b5e20;

#[must_use]
pub fn c(hex: u32) -> Rgba {
    rgb(hex)
}

#[must_use]
pub fn level_label(level: Level) -> &'static str {
    match level {
        Level::None => "Not protected",
        Level::Ingested => "One copy",
        Level::TravelSafe => "Travel-safe",
        Level::SafeToFormat => "Safe to format",
        Level::Archived => "Archived offsite",
    }
}

#[must_use]
pub fn level_label_str(level: &str) -> &str {
    match level {
        "None" => "Not protected",
        "Ingested" => "One copy",
        "TravelSafe" => "Travel-safe",
        "SafeToFormat" => "Safe to format",
        "Archived" => "Archived offsite",
        other => other,
    }
}

#[must_use]
pub fn level_hex(level: Level) -> u32 {
    match level {
        Level::None => LEVEL_NONE,
        Level::Ingested => LEVEL_INGESTED,
        Level::TravelSafe => LEVEL_TRAVEL,
        Level::SafeToFormat => LEVEL_SAFE,
        Level::Archived => LEVEL_ARCHIVED,
    }
}

#[must_use]
pub fn level_hex_str(level: &str) -> u32 {
    match level {
        "None" => LEVEL_NONE,
        "Ingested" => LEVEL_INGESTED,
        "TravelSafe" => LEVEL_TRAVEL,
        "SafeToFormat" => LEVEL_SAFE,
        "Archived" => LEVEL_ARCHIVED,
        _ => BORDER_DEFAULT,
    }
}

#[must_use]
pub fn level_badge(level: Level) -> AnyElement {
    pill(level_label(level), level_hex(level)).into_any_element()
}

#[must_use]
pub fn level_badge_str(level: &str) -> AnyElement {
    pill(level_label_str(level), level_hex_str(level)).into_any_element()
}

#[must_use]
pub fn pill(label: impl Into<SharedString>, bg_hex: u32) -> Div {
    div()
        .px(px(8.0))
        .py(px(2.0))
        .rounded(px(999.0))
        .bg(c(bg_hex))
        .text_color(c(WHITE))
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(label.into())
}

#[must_use]
pub fn muted_pill(label: impl Into<SharedString>) -> Div {
    div()
        .px(px(8.0))
        .py(px(2.0))
        .rounded(px(999.0))
        .bg(c(BG_ELEVATED))
        .border_1()
        .border_color(c(BORDER_DEFAULT))
        .text_color(c(INK_SECONDARY))
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(label.into())
}

#[must_use]
pub fn panel() -> Div {
    div()
        .bg(c(BG_PANEL))
        .border_1()
        .border_color(c(BORDER_SUBTLE))
        .rounded(px(10.0))
        .p(px(16.0))
}

#[must_use]
pub fn section_label(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(INK_TERTIARY))
        .child(text.into().to_uppercase())
}

#[must_use]
pub fn view_header(title: impl Into<SharedString>, subtitle: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .text_size(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c(INK_PRIMARY))
                .child(title.into()),
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(c(INK_SECONDARY))
                .child(subtitle.into()),
        )
}

#[must_use]
pub fn primary_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
) -> gpui::Stateful<Div> {
    let base = div()
        .id(id.into())
        .px(px(14.0))
        .py(px(7.0))
        .rounded(px(6.0))
        .text_size(px(13.0))
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_nowrap()
        .child(label.into());
    if disabled {
        base.bg(c(BG_ELEVATED))
            .text_color(c(INK_TERTIARY))
            .cursor_default()
    } else {
        base.bg(c(ACCENT_FILL))
            .hover(|s| s.bg(c(ACCENT_FILL_HOVER)))
            .text_color(c(WHITE))
            .cursor_pointer()
    }
}

#[must_use]
pub fn secondary_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
) -> gpui::Stateful<Div> {
    let base = div()
        .id(id.into())
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .border_1()
        .border_color(c(BORDER_DEFAULT))
        .text_size(px(13.0))
        .font_weight(FontWeight::NORMAL)
        .whitespace_nowrap()
        .child(label.into());
    if disabled {
        base.bg(c(BG_PANEL))
            .text_color(c(INK_TERTIARY))
            .cursor_default()
    } else {
        base.bg(c(BG_ELEVATED))
            .hover(|s| s.bg(c(BG_HOVER)))
            .text_color(c(INK_PRIMARY))
            .cursor_pointer()
    }
}

#[must_use]
pub fn ghost_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<Div> {
    div()
        .id(id.into())
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(6.0))
        .text_size(px(12.0))
        .text_color(c(INK_SECONDARY))
        .hover(|s| s.bg(c(BG_HOVER)).text_color(c(INK_PRIMARY)))
        .cursor_pointer()
        .whitespace_nowrap()
        .child(label.into())
}

#[must_use]
pub fn chip_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    active: bool,
) -> gpui::Stateful<Div> {
    let base = div()
        .id(id.into())
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(6.0))
        .border_1()
        .text_size(px(12.0))
        .cursor_pointer()
        .whitespace_nowrap()
        .child(label.into());
    if active {
        base.bg(c(ACCENT_FILL))
            .border_color(c(BORDER_ACCENT))
            .text_color(c(WHITE))
            .font_weight(FontWeight::SEMIBOLD)
    } else {
        base.bg(c(BG_ELEVATED))
            .border_color(c(BORDER_SUBTLE))
            .hover(|s| s.bg(c(BG_HOVER)))
            .text_color(c(INK_SECONDARY))
    }
}

#[must_use]
pub fn fmt_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64 / 1024.0;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", units[i])
    } else if v >= 10.0 {
        format!("{v:.1} {}", units[i])
    } else {
        format!("{v:.2} {}", units[i])
    }
}

#[must_use]
pub fn fmt_duration(seconds: Option<f64>) -> String {
    let Some(s) = seconds else {
        return "—".into();
    };
    let total = s.round().max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let sec = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

#[must_use]
pub fn fmt_age(seconds: Option<f64>) -> String {
    let Some(s) = seconds else {
        return "never".into();
    };
    if s < 120.0 {
        "just now".into()
    } else if s < 7200.0 {
        format!("{} min ago", (s / 60.0).round() as u64)
    } else if s < 172_800.0 {
        format!("{} h ago", (s / 3600.0).round() as u64)
    } else {
        format!("{} d ago", (s / 86_400.0).round() as u64)
    }
}

#[must_use]
pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
