//! Style-agnostic semantic component factories backed by `gpui-kit` widgets and
//! [`crate::tokens::DesignTokens`].
//!
//! Every helper returns the underlying `gpui-kit` widget directly wherever possible so callers can
//! chain layout, sizing, click handlers, IDs, or extra children without wrapper overhead.

use gpui_kit::assets::{IconName as LucideIconName, icon_assets};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _,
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
    AnyElement, App, AssetSource as _, Div, ElementId, Entity, Hsla, ImageSource,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, SharedString, Stateful,
    StyleRefinement, Styled as _, StyledImage as _, div, img, px,
};

icon_assets!(
    PluginIconAssets,
    [
        Search, Calculator, Clipboard, Eye, SquareMenu, Camera, Image, Code, Terminal, FileText,
        Folder, Settings, Sparkles, Layers, Wrench, Package, Command, Palette, Blocks, Puzzle,
    ]
);

icon_assets!(
    pub FileTypeIconAssets,
    [
        Folder,
        FolderOpen,
        AppWindow,
        Terminal,
        FileCode,
        FileBraces,
        FileCog,
        Database,
        FileText,
        BookOpen,
        FileSpreadsheet,
        Presentation,
        FileImage,
        FilePlay,
        FileMusic,
        FileArchive,
        File,
    ]
);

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
pub fn empty_state(title: impl Into<SharedString>, description: impl Into<SharedString>) -> Empty {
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
pub fn tonal_button(id: impl Into<ElementId>, label: impl Into<SharedString>, cx: &App) -> Button {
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
pub fn ghost_button(id: impl Into<ElementId>, label: impl Into<SharedString>, cx: &App) -> Button {
    let tokens = design_tokens(cx);
    Button::new(id)
        .ghost()
        .rounded(ButtonRounded::Size(px(tokens.button_radius)))
        .label(label)
}

/// Destructive / reset action button styled by [`DesignTokens::button_radius`].
pub fn danger_button(id: impl Into<ElementId>, label: impl Into<SharedString>, cx: &App) -> Button {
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
        theme
            .primary
            .opacity((tokens.accent_tint_opacity + 0.10).min(1.0)),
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

/// Maps an author-configured lowercase plugin icon key to a bundled Lucide icon.
///
/// Input is trimmed and ASCII-lowercased; `None` or unrecognized keys fall back to
/// [`LucideIconName::Puzzle`].
pub fn resolve_plugin_icon(icon_key: Option<&str>) -> LucideIconName {
    let Some(raw) = icon_key else {
        return LucideIconName::Puzzle;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "search" => LucideIconName::Search,
        "calculator" | "calc" => LucideIconName::Calculator,
        "clipboard" => LucideIconName::Clipboard,
        "preview" | "eye" => LucideIconName::Eye,
        "menu" | "context-menu" => LucideIconName::SquareMenu,
        "camera" | "capture" | "screenshot" => LucideIconName::Camera,
        "image" => LucideIconName::Image,
        "code" => LucideIconName::Code,
        "terminal" => LucideIconName::Terminal,
        "file" | "file-text" => LucideIconName::FileText,
        "folder" => LucideIconName::Folder,
        "settings" => LucideIconName::Settings,
        "sparkles" => LucideIconName::Sparkles,
        "layers" => LucideIconName::Layers,
        "wrench" | "tool" => LucideIconName::Wrench,
        "package" => LucideIconName::Package,
        "command" => LucideIconName::Command,
        "palette" => LucideIconName::Palette,
        "blocks" => LucideIconName::Blocks,
        "puzzle" => LucideIconName::Puzzle,
        _ => LucideIconName::Puzzle,
    }
}

/// Renders a bundled monochrome Lucide icon for `icon_key` without a tile container.
pub fn plugin_icon(icon_key: Option<&str>, icon_px: f32, icon_color: Hsla) -> Icon {
    plugin_icon_element(resolve_plugin_icon(icon_key), icon_px, icon_color)
}

fn plugin_icon_element(icon_name: LucideIconName, icon_px: f32, icon_color: Hsla) -> Icon {
    // Load from the embedded subset so plugin icons still render when the host registers
    // `gpui_kit::assets::Assets` instead of `AllAssets`.
    let icon = match PluginIconAssets.load(icon_name.path().as_ref()) {
        Ok(Some(bytes)) => Icon::default().data(&bytes),
        _ => Icon::new(icon_name),
    };
    icon.with_size(px(icon_px)).text_color(icon_color)
}

/// Rounded squircle plugin icon tile governed by [`DesignTokens`] and theme tokens.
///
/// Renders `custom_icon` when provided (falling back to the resolved Lucide icon if decoding
/// fails), otherwise renders the bundled SVG for [`resolve_plugin_icon`]. Custom images derive a
/// unique element ID from `id` (`(id, "img")`) to avoid accessibility node ID collisions inside
/// loops.
pub fn plugin_icon_tile(
    id: impl Into<ElementId>,
    icon_key: Option<&str>,
    custom_icon: Option<ImageSource>,
    active: bool,
    tile_px: f32,
    cx: &App,
) -> Stateful<Div> {
    let tile_id = id.into();
    let img_id = (tile_id.clone(), "img");
    let theme = cx.theme();
    let tokens = design_tokens(cx);
    let (bg, border, icon_color) = if active {
        (
            theme.primary.opacity(tokens.accent_tint_opacity),
            theme
                .primary
                .opacity((tokens.accent_tint_opacity + 0.08).min(1.0)),
            theme.primary,
        )
    } else {
        (theme.muted, theme.border, theme.muted_foreground)
    };

    let icon_name = resolve_plugin_icon(icon_key);
    let icon_px = (tile_px * 0.52).round();
    let img_px = (tile_px - 8.0).max(0.0);

    let tile = div()
        .id(tile_id)
        .w(px(tile_px))
        .h(px(tile_px))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .rounded(px(tokens.input_radius))
        .bg(bg)
        .border_1()
        .border_color(border);

    if let Some(source) = custom_icon {
        tile.child(
            img(source)
                .id(img_id)
                .w(px(img_px))
                .h(px(img_px))
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || {
                    plugin_icon_element(icon_name, icon_px, icon_color).into_any_element()
                }),
        )
    } else {
        tile.child(plugin_icon_element(icon_name, icon_px, icon_color))
    }
}

/// Semantic color tone for file-type icon tiles, resolved against the active theme palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileIconTone {
    Primary,
    Info,
    Success,
    Warning,
    Danger,
    Neutral,
}

impl FileIconTone {
    /// Resolves this tone to its corresponding `Hsla` color from the active theme.
    pub fn color(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Self::Primary => theme.primary,
            Self::Info => theme.info,
            Self::Success => theme.success,
            Self::Warning => theme.warning,
            Self::Danger => theme.danger,
            Self::Neutral => theme.muted_foreground,
        }
    }
}

/// Resolves a directory, application, or file extension to a bundled Lucide icon and calm
/// semantic [`FileIconTone`].
///
/// `ext` is normalized by trimming whitespace, stripping leading `.` characters, and
/// ASCII-lowercasing. Precedence is `is_dir`, then `is_app`, then `ext`.
pub fn resolve_file_icon(ext: &str, is_dir: bool, is_app: bool) -> (LucideIconName, FileIconTone) {
    if is_dir {
        return (LucideIconName::Folder, FileIconTone::Warning);
    }
    if is_app {
        return (LucideIconName::AppWindow, FileIconTone::Primary);
    }

    let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    match normalized.as_str() {
        "exe" | "lnk" | "url" | "msi" => (LucideIconName::AppWindow, FileIconTone::Primary),
        "bat" | "cmd" => (LucideIconName::Terminal, FileIconTone::Primary),
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "go" | "java" | "c" | "cpp" | "h" | "hpp"
        | "cs" | "rb" | "php" | "swift" | "kt" | "scala" | "lua" | "sh" | "ps1" | "sql"
        | "html" | "css" | "scss" | "vue" | "svelte" => {
            (LucideIconName::FileCode, FileIconTone::Info)
        }
        "json" | "toml" | "yaml" | "yml" | "xml" => {
            (LucideIconName::FileBraces, FileIconTone::Info)
        }
        "ini" | "cfg" | "conf" | "env" | "lock" => (LucideIconName::FileCog, FileIconTone::Neutral),
        "db" | "sqlite" | "sqlite3" | "sqlitedb" => (LucideIconName::Database, FileIconTone::Info),
        "md" | "markdown" | "txt" | "log" | "rst" => {
            (LucideIconName::FileText, FileIconTone::Neutral)
        }
        "pdf" => (LucideIconName::FileText, FileIconTone::Danger),
        "doc" | "docx" | "rtf" | "odt" => (LucideIconName::FileText, FileIconTone::Info),
        "epub" => (LucideIconName::BookOpen, FileIconTone::Info),
        "xls" | "xlsx" | "csv" | "tsv" | "ods" => {
            (LucideIconName::FileSpreadsheet, FileIconTone::Success)
        }
        "ppt" | "pptx" | "odp" | "key" => (LucideIconName::Presentation, FileIconTone::Warning),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" | "psd" | "tiff"
        | "heic" => (LucideIconName::FileImage, FileIconTone::Success),
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" => {
            (LucideIconName::FilePlay, FileIconTone::Danger)
        }
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" => {
            (LucideIconName::FileMusic, FileIconTone::Primary)
        }
        "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "zst" | "iso" => {
            (LucideIconName::FileArchive, FileIconTone::Warning)
        }
        _ => (LucideIconName::File, FileIconTone::Neutral),
    }
}

/// Renders a Lucide icon loaded from [`FileTypeIconAssets`] so file-type icons work regardless of
/// whether the host registers `gpui_kit::assets::Assets` or `AllAssets`.
pub fn file_icon_element(icon_name: LucideIconName, icon_px: f32, icon_color: Hsla) -> Icon {
    let icon = match FileTypeIconAssets.load(icon_name.path().as_ref()) {
        Ok(Some(bytes)) => Icon::default().data(&bytes),
        _ => Icon::new(icon_name),
    };
    icon.with_size(px(icon_px)).text_color(icon_color)
}

/// Rounded file-type icon tile styled with [`DesignTokens`] and active theme semantic colors.
///
/// When `image_src` is `Some`, renders the native/decoded image cleanly without a heavy tinted
/// backing and falls back to the resolved tonal vector icon tile if decoding fails. The child
/// image derives a unique element ID (`(id, "img")`) to avoid Windows UIA duplicate node IDs.
pub fn file_icon_tile(
    id: impl Into<ElementId>,
    ext: &str,
    is_dir: bool,
    is_app: bool,
    image_src: Option<ImageSource>,
    tile_px: f32,
    cx: &App,
) -> AnyElement {
    let tile_id = id.into();
    let img_id = (tile_id.clone(), "img");
    let tokens = design_tokens(cx);
    let (icon_name, tone) = resolve_file_icon(ext, is_dir, is_app);
    let tone_color = tone.color(cx);
    let radius = (tokens.input_radius * (tile_px / 40.0)).max(6.0);
    let icon_px = (tile_px * 0.56).round().max(12.0);
    let tint_bg = tone_color.opacity(tokens.accent_tint_opacity);

    let base = div()
        .id(tile_id)
        .w(px(tile_px))
        .h(px(tile_px))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .rounded(px(radius));

    if let Some(source) = image_src {
        base.child(
            img(source)
                .id(img_id)
                .w(px(tile_px))
                .h(px(tile_px))
                .object_fit(ObjectFit::Contain)
                .with_fallback(move || {
                    div()
                        .w(px(tile_px))
                        .h(px(tile_px))
                        .rounded(px(radius))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(tint_bg)
                        .child(file_icon_element(icon_name, icon_px, tone_color))
                        .into_any_element()
                }),
        )
        .into_any_element()
    } else {
        base.bg(tint_bg)
            .child(file_icon_element(icon_name, icon_px, tone_color))
            .into_any_element()
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_plugin_icon_maps_aliases_and_falls_back_to_puzzle() {
        let cases = [
            (Some("search"), LucideIconName::Search),
            (Some("  SEARCH "), LucideIconName::Search),
            (Some("calculator"), LucideIconName::Calculator),
            (Some("calc"), LucideIconName::Calculator),
            (Some("clipboard"), LucideIconName::Clipboard),
            (Some("preview"), LucideIconName::Eye),
            (Some("eye"), LucideIconName::Eye),
            (Some("menu"), LucideIconName::SquareMenu),
            (Some("context-menu"), LucideIconName::SquareMenu),
            (Some("camera"), LucideIconName::Camera),
            (Some("capture"), LucideIconName::Camera),
            (Some("screenshot"), LucideIconName::Camera),
            (Some("image"), LucideIconName::Image),
            (Some("code"), LucideIconName::Code),
            (Some("terminal"), LucideIconName::Terminal),
            (Some("file"), LucideIconName::FileText),
            (Some("file-text"), LucideIconName::FileText),
            (Some("folder"), LucideIconName::Folder),
            (Some("settings"), LucideIconName::Settings),
            (Some("sparkles"), LucideIconName::Sparkles),
            (Some("layers"), LucideIconName::Layers),
            (Some("wrench"), LucideIconName::Wrench),
            (Some("tool"), LucideIconName::Wrench),
            (Some("package"), LucideIconName::Package),
            (Some("command"), LucideIconName::Command),
            (Some("palette"), LucideIconName::Palette),
            (Some("blocks"), LucideIconName::Blocks),
            (Some("puzzle"), LucideIconName::Puzzle),
            (Some("unknown-key"), LucideIconName::Puzzle),
            (Some(""), LucideIconName::Puzzle),
            (None, LucideIconName::Puzzle),
        ];

        for (key, expected) in cases {
            let actual = resolve_plugin_icon(key);
            assert_eq!(actual, expected, "key={key:?}");
            assert!(
                matches!(PluginIconAssets.load(actual.path().as_ref()), Ok(Some(_))),
                "missing embedded SVG for {actual:?}"
            );
        }
    }

    #[test]
    fn resolve_file_icon_covers_all_categories_and_embeds_every_svg() {
        let assert_embedded = |icon: LucideIconName, context: &str| {
            assert!(
                matches!(FileTypeIconAssets.load(icon.path().as_ref()), Ok(Some(_))),
                "missing embedded SVG for {icon:?} ({context})"
            );
        };

        // Precedence and normalization
        let dir_icon = resolve_file_icon(".exe", true, true);
        assert_eq!(dir_icon, (LucideIconName::Folder, FileIconTone::Warning));
        assert_embedded(dir_icon.0, "dir precedence");

        let app_icon = resolve_file_icon(".rs", false, true);
        assert_eq!(app_icon, (LucideIconName::AppWindow, FileIconTone::Primary));
        assert_embedded(app_icon.0, "app precedence");

        assert_eq!(
            resolve_file_icon("  .RS ", false, false),
            (LucideIconName::FileCode, FileIconTone::Info)
        );
        assert_eq!(
            resolve_file_icon("..PDF", false, false),
            (LucideIconName::FileText, FileIconTone::Danger)
        );

        let category_cases: &[(&[&str], LucideIconName, FileIconTone)] = &[
            (
                &["exe", "lnk", "url", "msi"],
                LucideIconName::AppWindow,
                FileIconTone::Primary,
            ),
            (
                &["bat", "cmd"],
                LucideIconName::Terminal,
                FileIconTone::Primary,
            ),
            (
                &[
                    "rs", "py", "js", "ts", "tsx", "jsx", "go", "java", "c", "cpp", "h", "hpp",
                    "cs", "rb", "php", "swift", "kt", "scala", "lua", "sh", "ps1", "sql", "html",
                    "css", "scss", "vue", "svelte",
                ],
                LucideIconName::FileCode,
                FileIconTone::Info,
            ),
            (
                &["json", "toml", "yaml", "yml", "xml"],
                LucideIconName::FileBraces,
                FileIconTone::Info,
            ),
            (
                &["ini", "cfg", "conf", "env", "lock"],
                LucideIconName::FileCog,
                FileIconTone::Neutral,
            ),
            (
                &["db", "sqlite", "sqlite3", "sqlitedb"],
                LucideIconName::Database,
                FileIconTone::Info,
            ),
            (
                &["md", "markdown", "txt", "log", "rst"],
                LucideIconName::FileText,
                FileIconTone::Neutral,
            ),
            (&["pdf"], LucideIconName::FileText, FileIconTone::Danger),
            (
                &["doc", "docx", "rtf", "odt"],
                LucideIconName::FileText,
                FileIconTone::Info,
            ),
            (&["epub"], LucideIconName::BookOpen, FileIconTone::Info),
            (
                &["xls", "xlsx", "csv", "tsv", "ods"],
                LucideIconName::FileSpreadsheet,
                FileIconTone::Success,
            ),
            (
                &["ppt", "pptx", "odp", "key"],
                LucideIconName::Presentation,
                FileIconTone::Warning,
            ),
            (
                &[
                    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg", "psd", "tiff", "heic",
                ],
                LucideIconName::FileImage,
                FileIconTone::Success,
            ),
            (
                &["mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v"],
                LucideIconName::FilePlay,
                FileIconTone::Danger,
            ),
            (
                &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma", "opus"],
                LucideIconName::FileMusic,
                FileIconTone::Primary,
            ),
            (
                &["zip", "7z", "rar", "tar", "gz", "bz2", "xz", "zst", "iso"],
                LucideIconName::FileArchive,
                FileIconTone::Warning,
            ),
            (
                &["", "   ", "unknownext", "."],
                LucideIconName::File,
                FileIconTone::Neutral,
            ),
        ];

        for &(exts, expected_icon, expected_tone) in category_cases {
            for &ext in exts {
                let actual = resolve_file_icon(ext, false, false);
                assert_eq!(actual, (expected_icon, expected_tone), "ext={ext:?}");
                assert_embedded(actual.0, ext);
            }
        }

        // Also ensure FolderOpen is embedded as part of FileTypeIconAssets.
        assert_embedded(LucideIconName::FolderOpen, "folder-open");
    }
}
