//! Thin Material 3 component factories backed by `gpui-kit` widgets and `cx.theme()` tokens.
//!
//! Every helper returns the underlying `gpui-kit` component directly so callers can chain layout,
//! sizing, click handlers, IDs, or extra children without wrapper overhead.

use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonCustomVariant, ButtonRounded, ButtonVariants as _},
    empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
    group_box::{GroupBox, GroupBoxVariants as _},
    kbd::Kbd,
    separator::Separator,
    tag::Tag,
};
use gpui_kit::{App, Div, ElementId, ParentElement as _, SharedString, StyleRefinement, Styled as _, div, px};

const PILL_RADIUS: f32 = 9999.0;
const M3_CARD_RADIUS: f32 = 16.0;

fn m3_card_content_style() -> StyleRefinement {
    StyleRefinement::default()
        .rounded(px(M3_CARD_RADIUS))
        .shadow_none()
}

/// Tonal filled surface card (`GroupBox` `Fill` variant) with generous radius and no shadow.
///
/// # Accessibility note
/// `GroupBox` defaults its element id to `"group-box"`. When rendering multiple sibling cards,
/// always chain a unique `.id(...)` on each card so child `Label::new` nodes never collide on
/// duplicate accessibility node IDs.
pub fn m3_surface_card() -> GroupBox {
    GroupBox::new()
        .fill()
        .content_style(m3_card_content_style())
}

/// Outlined surface card (`GroupBox` `Outline` variant) with generous radius and no shadow.
///
/// # Accessibility note
/// `GroupBox` defaults its element id to `"group-box"`. When rendering multiple sibling cards,
/// always chain a unique `.id(...)` on each card so child `Label::new` nodes never collide on
/// duplicate accessibility node IDs.
pub fn m3_outlined_card() -> GroupBox {
    GroupBox::new()
        .outline()
        .content_style(m3_card_content_style())
}

/// Primary filled pill button.
pub fn m3_filled_pill_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> Button {
    Button::new(id)
        .primary()
        .rounded(ButtonRounded::Size(px(PILL_RADIUS)))
        .label(label)
}

/// Tonal container pill button using `ButtonCustomVariant` and theme tokens.
///
/// Note: `gpui-component` renders `ButtonCustomVariant::color` at 20% opacity via
/// `mix_oklab(transparent, 0.2)` at rest, so passing `theme.primary` yields a subtle Material 3
/// tonal fill across all 6 Light and Dark themes without overriding `Button`'s disabled/hover
/// styling.
pub fn m3_tonal_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Button {
    let theme = cx.theme();
    let variant = ButtonCustomVariant::new(cx)
        .color(theme.primary)
        .foreground(theme.accent_foreground)
        .hover(theme.secondary_hover)
        .active(theme.secondary_active);
    Button::new(id)
        .custom(variant)
        .rounded(ButtonRounded::Size(px(PILL_RADIUS)))
        .label(label)
}

/// Outlined pill button.
pub fn m3_outlined_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> Button {
    Button::new(id)
        .outline()
        .rounded(ButtonRounded::Size(px(PILL_RADIUS)))
        .label(label)
}

/// Low-emphasis ghost/text pill button with subtle hover surface.
pub fn m3_text_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> Button {
    Button::new(id)
        .ghost()
        .rounded(ButtonRounded::Size(px(PILL_RADIUS)))
        .label(label)
}

/// Compact pill chip (`Tag` `Custom` variant) for category, rule-kind, or permission tags.
pub fn m3_chip(label: impl Into<SharedString>, selected: bool, cx: &App) -> Tag {
    let theme = cx.theme();
    let (bg, fg, border) = if selected {
        (
            theme.accent,
            theme.accent_foreground,
            theme.primary.opacity(0.35),
        )
    } else {
        (
            theme.muted.opacity(0.65),
            theme.muted_foreground,
            theme.border,
        )
    };
    Tag::custom(bg, fg, border)
        .small()
        .rounded(px(PILL_RADIUS))
        .child(label.into())
}

/// Tonal accent badge (`Tag` `Custom` variant) for mode/status indicators.
pub fn m3_status_badge(label: impl Into<SharedString>, cx: &App) -> Tag {
    let theme = cx.theme();
    Tag::custom(
        theme.primary.opacity(0.14),
        theme.primary,
        theme.primary.opacity(0.24),
    )
    .small()
    .rounded(px(PILL_RADIUS))
    .child(label.into())
}

/// Clean Material 3 section header.
///
/// Uses a plain `div` instead of `Label::new` so calling this helper multiple times within the
/// same container never collides on `Label`'s `#[track_caller]` default `ElementId`.
pub fn m3_section_header(title: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_sm()
        .font_medium()
        .text_color(cx.theme().foreground)
        .child(title.into())
}

/// Keyboard shortcut chip wrapping `gpui_kit::component::kbd::Kbd::label`.
pub fn m3_kbd(shortcut: impl Into<SharedString>) -> Kbd {
    Kbd::label(shortcut)
}

/// Centered empty state wrapping `Empty`, `EmptyHeader`, `EmptyTitle`, and `EmptyDescription`.
pub fn m3_empty_state(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
) -> Empty {
    Empty::new().header(
        EmptyHeader::new()
            .title(EmptyTitle::new().child(title.into()))
            .description(EmptyDescription::new().child(description.into())),
    )
}

/// Horizontal divider wrapping `Separator::horizontal()`.
pub fn m3_separator() -> Separator {
    Separator::horizontal()
}
