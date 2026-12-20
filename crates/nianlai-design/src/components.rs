//! Style-agnostic semantic component factories backed by `gpui-kit` widgets and
//! [`crate::tokens::DesignTokens`].
//!
//! Every helper returns the underlying `gpui-kit` widget directly wherever possible so callers can
//! chain layout, sizing, click handlers, IDs, or extra children without wrapper overhead.

use gpui_kit::assets::IconName as LucideIconName;
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _,
    avatar::Avatar,
    button::{Button, ButtonCustomVariant, ButtonRounded, ButtonVariants as _},
    empty::{Empty, EmptyDescription, EmptyHeader, EmptyTitle},
    group_box::{GroupBox, GroupBoxVariants as _},
    input::{InputState, NumberInput},
    kbd::Kbd,
    label::Label,
    progress::Progress,
    scroll::{Scrollable, ScrollableElement as _},
    separator::Separator,
    tag::Tag,
};
use gpui_kit::{
    AnyElement, App, Div, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Stateful, StyleRefinement, Styled as _, div, px,
};

use crate::tokens::{CardSurface, DesignTokens, design_tokens};

fn card_content_style(tokens: DesignTokens) -> StyleRefinement {
    let style = StyleRefinement::default()
        .rounded(px(tokens.card_radius))
        .p(px(tokens.card_padding))
        .gap(px(tokens.card_gap));
    if tokens.card_shadow {
        style.shadow_xs()
    } else {
        style.shadow_none()
    }
}

/// Surface card container (`GroupBox`) governed by the active [`DesignTokens::card_variant`],
/// radius, padding, gap, and shadow policy.
///
/// # Accessibility note
/// `GroupBox` defaults its element id to `"group-box"`. When rendering multiple sibling cards,
/// always chain a unique `.id(...)` on each card so child `Label::new` nodes never collide on
/// duplicate accessibility node IDs.
pub fn surface_card(cx: &App) -> GroupBox {
    let tokens = design_tokens(cx);
    let base = match tokens.card_variant {
        CardSurface::Filled => GroupBox::new().fill(),
        CardSurface::Outlined => GroupBox::new().outline(),
    };
    base.content_style(card_content_style(tokens))
}

/// Outlined surface card container (`GroupBox` `Outline` variant) respecting active card radius,
/// padding, gap, and shadow tokens.
///
/// # Accessibility note
/// `GroupBox` defaults its element id to `"group-box"`. When rendering multiple sibling cards,
/// always chain a unique `.id(...)` on each card so child `Label::new` nodes never collide on
/// duplicate accessibility node IDs.
pub fn outlined_card(cx: &App) -> GroupBox {
    let tokens = design_tokens(cx);
    GroupBox::new()
        .outline()
        .content_style(card_content_style(tokens))
}

/// Clean section heading.
///
/// Uses a plain `div` instead of `Label::new` so calling this helper multiple times within the
/// same container never collides on `Label`'s `#[track_caller]` default `ElementId`.
pub fn section_header(title: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_sm()
        .font_medium()
        .text_color(cx.theme().foreground)
        .child(title.into())
}

/// Standard horizontal setting row with left title/description and right control slot.
///
/// Internal `Label` nodes derive unique IDs from `id` (`(id, "title")` and `(id, "desc")`), so
/// rendering multiple rows inside a loop stays free of duplicate accessibility node IDs under
/// Windows UIA as long as each row receives a distinct `id`.
pub fn setting_row(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
    cx: &App,
) -> AnyElement {
    let row_id = id.into();
    let title_id = (row_id.clone(), "title");
    let desc_id = (row_id.clone(), "desc");
    let theme = cx.theme();

    let mut text_col = div().flex_1().min_w_0().flex().flex_col().gap_0p5().child(
        Label::new(title)
            .id(title_id)
            .text_sm()
            .font_medium()
            .text_color(theme.foreground),
    );
    if let Some(desc) = description {
        text_col = text_col.child(
            Label::new(desc)
                .id(desc_id)
                .text_xs()
                .text_color(theme.muted_foreground)
                .whitespace_normal(),
        );
    }

    div()
        .id(row_id)
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(text_col)
        .child(div().flex_shrink_0().child(control))
        .into_any_element()
}

/// Horizontal divider wrapping `Separator::horizontal()`.
pub fn separator() -> Separator {
    Separator::horizontal()
}

/// Centered empty state wrapping `Empty`, `EmptyHeader`, `EmptyTitle`, and `EmptyDescription`.
pub fn empty_state(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
) -> Empty {
    Empty::new().header(
        EmptyHeader::new()
            .title(EmptyTitle::new().child(title.into()))
            .description(EmptyDescription::new().child(description.into())),
    )
}

/// Vertically scrollable flex container with an explicit element ID so each call site keeps its
/// own independent scroll state instead of sharing this helper's `#[track_caller]` location.
pub fn scroll_area(id: impl Into<ElementId>) -> Scrollable<Div> {
    div().flex_1().min_h_0().overflow_y_scrollbar().id(id)
}

/// Primary filled action button styled by [`DesignTokens::button_radius`].
pub fn primary_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Button {
    let tokens = design_tokens(cx);
    Button::new(id)
        .primary()
        .rounded(ButtonRounded::Size(px(tokens.button_radius)))
        .label(label)
}

/// Tonal container button using `ButtonCustomVariant` and theme tokens.
///
/// Note: `gpui-component` renders `ButtonCustomVariant::color` at 20% opacity via
/// `mix_oklab(transparent, 0.2)` at rest, so passing `theme.primary` yields a subtle tonal fill
/// across all Light and Dark themes without overriding disabled/hover styling.
pub fn tonal_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Button {
    let theme = cx.theme();
    let tokens = design_tokens(cx);
    let variant = ButtonCustomVariant::new(cx)
        .color(theme.primary)
        .foreground(theme.accent_foreground)
        .hover(theme.secondary_hover)
        .active(theme.secondary_active);
    Button::new(id)
        .custom(variant)
        .rounded(ButtonRounded::Size(px(tokens.button_radius)))
        .label(label)
}

/// Secondary outlined button styled by [`DesignTokens::button_radius`].
pub fn secondary_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Button {
    let tokens = design_tokens(cx);
    Button::new(id)
        .outline()
        .rounded(ButtonRounded::Size(px(tokens.button_radius)))
        .label(label)
}

/// Low-emphasis ghost button styled by [`DesignTokens::button_radius`].
pub fn ghost_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Button {
    let tokens = design_tokens(cx);
    Button::new(id)
        .ghost()
        .rounded(ButtonRounded::Size(px(tokens.button_radius)))
        .label(label)
}

/// Destructive / reset action button styled by [`DesignTokens::button_radius`].
pub fn danger_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Button {
    let tokens = design_tokens(cx);
    Button::new(id)
        .danger()
        .rounded(ButtonRounded::Size(px(tokens.button_radius)))
        .label(label)
}

/// Back-navigation ghost button with a leading left-arrow icon for two-level subpages.
pub fn breadcrumb_back(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Button {
    ghost_button(id, label, cx).icon(LucideIconName::ArrowLeft)
}

/// Compact chip (`Tag` `Custom` variant) for category, rule-kind, or permission tags.
pub fn chip(label: impl Into<SharedString>, selected: bool, cx: &App) -> Tag {
    let theme = cx.theme();
    let tokens = design_tokens(cx);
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
        .rounded(px(tokens.chip_radius))
        .child(label.into())
}

/// Tonal accent badge (`Tag` `Custom` variant) for mode and status indicators.
pub fn status_badge(label: impl Into<SharedString>, cx: &App) -> Tag {
    let theme = cx.theme();
    let tokens = design_tokens(cx);
    Tag::custom(
        theme.primary.opacity(tokens.accent_tint_opacity),
        theme.primary,
        theme.primary.opacity((tokens.accent_tint_opacity + 0.10).min(1.0)),
    )
    .small()
    .rounded(px(tokens.chip_radius))
    .child(label.into())
}

/// Keyboard shortcut chip wrapping `gpui_kit::component::kbd::Kbd::label`.
pub fn kbd(shortcut: impl Into<SharedString>) -> Kbd {
    Kbd::label(shortcut)
}

/// Compact initials avatar badge wrapping `gpui_kit::component::avatar::Avatar`.
pub fn avatar_badge(label: impl Into<SharedString>) -> Avatar {
    Avatar::new().name(label).small()
}

/// Linear horizontal progress bar wrapping `gpui_kit::component::progress::Progress`.
///
/// Always pass a unique `id` when multiple progress bars render side by side.
pub fn progress_bar(id: impl Into<ElementId>, value_0_to_100: f32) -> Progress {
    Progress::new(id).value(value_0_to_100)
}

/// Numeric `- / +` stepper input wrapping `gpui_kit::component::input::NumberInput`.
///
/// Note: `gpui_kit::component::stepper::Stepper` is a multi-step wizard indicator rather than a
/// numeric spinner, so numeric settings (such as precision or size limits) use `NumberInput`.
pub fn number_control(state: &Entity<InputState>) -> NumberInput {
    NumberInput::new(state)
}

/// Style-agnostic navigation item driven by [`DesignTokens::nav_item_radius`] and
/// [`DesignTokens::selected_tint_opacity`].
pub fn nav_item(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let tokens = design_tokens(cx);
    let mut item = div()
        .id(id)
        .w_full()
        .px_3p5()
        .py_2()
        .rounded(px(tokens.nav_item_radius))
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .cursor_pointer();
    if selected {
        item = item
            .bg(theme.primary.opacity(tokens.selected_tint_opacity))
            .text_color(theme.primary)
            .font_medium();
    } else {
        item = item.text_color(theme.muted_foreground).hover(|s| {
            s.bg(theme.secondary_hover.opacity(0.6))
                .text_color(theme.foreground)
        });
    }
    item.child(label.into())
}
