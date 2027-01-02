//! Official Windows system settings and administration tools search extension.

mod catalog;

use std::sync::{Arc, LazyLock};

use catalog::{SETTING_TOOLS, SettingToolDef};
use ib_pinyin::matcher::PinyinMatcher;
use ib_pinyin::pinyin::{PinyinData, PinyinNotation};
use nianova_ext_sdk::{
    CommandContribution, CommandHandler, EXT_API_VERSION, ExtensionHost, ExtensionKind,
    ExtensionManifest, HostClipboard, HostNotifier, HostShellLauncher, NianovaError,
    NianovaExtension, Permission, Result, SearchProvider, SearchQuery, SearchResultAction,
    SearchResultItem, SearchResultPlacement,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

pub const EXT_WIN_SETTINGS_ID: &str = "official.win-settings";
pub const CMD_WIN_SETTINGS_OPEN: &str = "official.win-settings.open";
pub const CMD_WIN_SETTINGS_COPY: &str = "official.win-settings.copy_command";
pub const SEARCH_PROVIDER_WIN_SETTINGS_ID: &str = "official.win-settings.search";

const SEARCH_PROVIDER_PRIORITY: i32 = 500;
const MIN_SCORE: i64 = 2_000;
const MAX_SCORE: i64 = 10_000;
const MAX_RESULTS: usize = 20;

const PINYIN_NOTATIONS: PinyinNotation =
    PinyinNotation::Ascii.union(PinyinNotation::AsciiFirstLetter);

static PINYIN_DATA: LazyLock<PinyinData> = LazyLock::new(|| PinyinData::new(PINYIN_NOTATIONS));

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShellTargetPayload {
    pub target: String,
    pub args: Option<String>,
    pub run_as_admin: bool,
}

fn encode_target_payload(target: &str, args: Option<&str>, run_as_admin: bool) -> String {
    serde_json::to_string(&ShellTargetPayload {
        target: target.to_owned(),
        args: args.map(str::to_owned),
        run_as_admin,
    })
    .unwrap_or_default()
}

fn decode_target_payload(payload: Option<&str>) -> Result<ShellTargetPayload> {
    let raw = payload
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| NianovaError::InvalidInput("missing shell target payload".into()))?;
    if let Ok(parsed) = serde_json::from_str::<ShellTargetPayload>(raw) {
        if parsed.target.trim().is_empty() {
            return Err(NianovaError::InvalidInput(
                "shell target must not be empty".into(),
            ));
        }
        return Ok(parsed);
    }
    Ok(ShellTargetPayload {
        target: raw.to_owned(),
        args: None,
        run_as_admin: false,
    })
}

fn command_display_text(target: &str, args: Option<&str>) -> String {
    match args.map(str::trim).filter(|a| !a.is_empty()) {
        Some(a) => format!("{target} {a}"),
        None => target.to_owned(),
    }
}

struct WinSettingsItem {
    id: String,
    title: String,
    title_lower: String,
    english_lower: String,
    aliases_lower: Vec<String>,
    cjk_texts: Vec<String>,
    subtitle: String,
    kind_label: &'static str,
    open_payload: String,
    secondary_actions: Vec<SearchResultAction>,
}

impl WinSettingsItem {
    fn from_def(def: &SettingToolDef) -> Self {
        let open_payload = encode_target_payload(def.target, def.args, false);
        let admin_payload = encode_target_payload(def.target, def.args, true);
        let command_text = command_display_text(def.target, def.args);
        let is_uri = def.target.starts_with("ms-settings:");

        let mut secondary_actions = vec![SearchResultAction {
            id: format!("{}.open", def.key),
            label: "打开".into(),
            command_id: CMD_WIN_SETTINGS_OPEN.into(),
            payload: Some(open_payload.clone()),
            is_danger: false,
        }];
        if def.can_elevate {
            secondary_actions.push(SearchResultAction {
                id: format!("{}.open_admin", def.key),
                label: "以管理员身份运行".into(),
                command_id: CMD_WIN_SETTINGS_OPEN.into(),
                payload: Some(admin_payload),
                is_danger: false,
            });
        }
        secondary_actions.push(SearchResultAction {
            id: format!("{}.copy", def.key),
            label: if is_uri { "复制 URI" } else { "复制命令" }.into(),
            command_id: CMD_WIN_SETTINGS_COPY.into(),
            payload: Some(command_text.clone()),
            is_danger: false,
        });

        let mut cjk_texts = vec![def.title.to_owned()];
        let mut aliases_lower: Vec<String> = Vec::with_capacity(def.aliases.len());
        for alias in def.aliases {
            if !alias.is_ascii() {
                cjk_texts.push((*alias).to_owned());
            }
            aliases_lower.push(alias.to_lowercase());
        }
        Self {
            id: format!("win-settings:{}", def.key),
            title: def.title.to_owned(),
            title_lower: def.title.to_lowercase(),
            english_lower: def.english.to_lowercase(),
            aliases_lower,
            cjk_texts,
            subtitle: command_text,
            kind_label: def.kind_label,
            open_payload,
            secondary_actions,
        }
    }

    fn score_texts(&self, query_lower: &str, pinyin: Option<&PinyinMatcher<'_>>) -> Option<i64> {
        let mut best: Option<i64> = None;
        let mut consider = |score: i64| {
            let clamped = score.clamp(MIN_SCORE, MAX_SCORE);
            if best.is_none_or(|b| clamped > b) {
                best = Some(clamped);
            }
        };

        let direct_score = |text: &str, exact: i64, prefix: i64, substr: i64| -> Option<i64> {
            if text == query_lower {
                Some(exact)
            } else if text.starts_with(query_lower) {
                Some(prefix)
            } else if text.contains(query_lower) {
                Some(substr)
            } else {
                None
            }
        };

        if let Some(s) = direct_score(&self.title_lower, 10_000, 8_600, 6_800) {
            consider(s);
        }
        if let Some(s) = direct_score(&self.english_lower, 9_600, 8_200, 6_200) {
            consider(s);
        }
        for alias in &self.aliases_lower {
            if let Some(s) = direct_score(alias, 9_700, 8_200, 6_400) {
                consider(s);
            }
        }

        if let Some(pm) = pinyin {
            for text in &self.cjk_texts {
                if let Some(m) = pm.find(text.as_str()) {
                    let offset = m.start().min(100) as i64;
                    let score = if m.is_pattern_partial() {
                        5_600 - offset
                    } else if m.start() == 0 && m.end() >= text.len() {
                        8_300
                    } else if m.start() == 0 {
                        8_000
                    } else {
                        7_000 - offset
                    };
                    consider(score);
                }
            }
        }
        best
    }

    fn score_query(&self, query: &str, pinyin: Option<&PinyinMatcher<'_>>) -> Option<i64> {
        if query.is_empty() {
            return None;
        }
        if let Some(s) = self.score_texts(query, pinyin) {
            return Some(s);
        }
        // Multi-token queries: every whitespace-separated token must match.
        let tokens: Vec<&str> = query.split_whitespace().filter(|t| !t.is_empty()).collect();
        if tokens.len() < 2 {
            return None;
        }
        let mut min_score = i64::MAX;
        for token in tokens {
            let token_pinyin = if token.is_ascii() {
                Some(build_pinyin_matcher(token))
            } else {
                None
            };
            let s = self.score_texts(token, token_pinyin.as_ref())?;
            min_score = min_score.min(s);
        }
        Some(min_score.clamp(MIN_SCORE, 6_500))
    }

    fn to_result(&self, score: i64) -> SearchResultItem {
        SearchResultItem {
            id: self.id.clone(),
            title: self.title.clone(),
            subtitle: self.subtitle.clone(),
            kind_label: self.kind_label.to_owned(),
            icon_key: Some("settings".into()),
            file_entry: None,
            command_id: Some(CMD_WIN_SETTINGS_OPEN.into()),
            payload: Some(self.open_payload.clone()),
            score: score.clamp(MIN_SCORE, MAX_SCORE),
            is_top_row: false,
            source_name: "Windows 系统设置".into(),
            placement: Some(SearchResultPlacement::Ranked),
            secondary_actions: self.secondary_actions.clone(),
        }
    }
}

fn build_pinyin_matcher(query_lower: &str) -> PinyinMatcher<'_> {
    PinyinMatcher::builder(query_lower)
        .pinyin_data(&PINYIN_DATA)
        .pinyin_notations(PINYIN_NOTATIONS)
        .is_pattern_partial(true)
        .analyze(true)
        .build()
}

fn build_available_items(launcher: Option<&Arc<dyn HostShellLauncher>>) -> Vec<WinSettingsItem> {
    SETTING_TOOLS
        .iter()
        .filter(|def| {
            if def.target.starts_with("ms-settings:") {
                return true;
            }
            match (def.probe, launcher) {
                (Some(rel), Some(launcher)) => launcher.system_tool_exists(rel),
                // When no shell launcher is available, keep the catalog visible so
                // tests/hosts without the service still discover settings metadata.
                _ => true,
            }
        })
        .map(WinSettingsItem::from_def)
        .collect()
}

struct WinSettingsSearchProvider {
    items: Vec<WinSettingsItem>,
}

impl SearchProvider for WinSettingsSearchProvider {
    fn id(&self) -> &str {
        SEARCH_PROVIDER_WIN_SETTINGS_ID
    }

    fn priority(&self) -> i32 {
        SEARCH_PROVIDER_PRIORITY
    }

    fn query(&self, query: &SearchQuery) -> Vec<SearchResultItem> {
        let q = query.text.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let pinyin = if q.is_ascii() {
            Some(build_pinyin_matcher(&q))
        } else {
            None
        };
        let mut scored: Vec<(&WinSettingsItem, i64)> = self
            .items
            .iter()
            .filter_map(|item| item.score_query(&q, pinyin.as_ref()).map(|s| (item, s)))
            .collect();
        scored.sort_by(|(a, sa), (b, sb)| sb.cmp(sa).then_with(|| a.id.cmp(&b.id)));
        let limit = if query.limit == 0 {
            MAX_RESULTS
        } else {
            query.limit.min(MAX_RESULTS)
        };
        scored
            .into_iter()
            .take(limit)
            .map(|(item, score)| item.to_result(score))
            .collect()
    }
}

struct WinSettingsOpenHandler {
    launcher: Arc<RwLock<Option<Arc<dyn HostShellLauncher>>>>,
}

impl CommandHandler for WinSettingsOpenHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        let spec = decode_target_payload(payload)?;
        let launcher = self
            .launcher
            .read()
            .clone()
            .ok_or_else(|| NianovaError::Platform("shell launcher unavailable".into()))?;
        launcher.open_shell_target(&spec.target, spec.args.as_deref(), spec.run_as_admin)
    }
}

struct WinSettingsCopyHandler {
    clipboard: Option<Arc<dyn HostClipboard>>,
    notifier: Arc<dyn HostNotifier>,
}

impl CommandHandler for WinSettingsCopyHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        let text = payload
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| NianovaError::InvalidInput("missing command text to copy".into()))?;
        let clipboard = self.clipboard.as_ref().ok_or_else(|| {
            NianovaError::PermissionDenied("clipboard write service unavailable".into())
        })?;
        clipboard.write_text(text)?;
        self.notifier.notify(&format!("已复制：{text}"));
        Ok(())
    }
}

/// Official extension exposing curated Windows settings in ranked search results.
pub struct WinSettingsExtension {
    manifest: ExtensionManifest,
    launcher: Arc<RwLock<Option<Arc<dyn HostShellLauncher>>>>,
}

impl Default for WinSettingsExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl WinSettingsExtension {
    pub fn new() -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_WIN_SETTINGS_ID.into(),
                display_name: "Windows 系统设置".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialExtension,
                description: "搜索并打开 Windows 系统设置、环境变量、控制面板与常用管理工具。"
                    .into(),
                icon_key: Some("settings".into()),
                permissions: vec![Permission::FileOps, Permission::ClipboardWrite],
                can_disable: true,
                default_enabled: true,
            },
            launcher: Arc::new(RwLock::new(None)),
        }
    }
}

impl NianovaExtension for WinSettingsExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        let launcher_opt = host.shell_launcher().ok();
        *self.launcher.write() = launcher_opt.clone();
        let items = build_available_items(launcher_opt.as_ref());

        host.register_command(CommandContribution {
            id: CMD_WIN_SETTINGS_OPEN.into(),
            title: "打开系统设置".into(),
            description: "打开选中的 Windows 设置页面或管理工具".into(),
            handler: Arc::new(WinSettingsOpenHandler {
                launcher: Arc::clone(&self.launcher),
            }),
        })?;
        host.register_command(CommandContribution {
            id: CMD_WIN_SETTINGS_COPY.into(),
            title: "复制设置命令".into(),
            description: "将设置 URI 或启动命令复制到剪贴板".into(),
            handler: Arc::new(WinSettingsCopyHandler {
                clipboard: host.clipboard().ok(),
                notifier: host.notifier(),
            }),
        })?;
        host.register_search_provider(Arc::new(WinSettingsSearchProvider { items }))?;
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {
        *self.launcher.write() = None;
    }

    fn on_settings_changed(&self, host: &dyn ExtensionHost) {
        let next = host.shell_launcher().ok();
        *self.launcher.write() = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nianova_ext_sdk::FileCategory;

    #[test]
    fn settings_search_ranks_chinese_aliases_and_pinyin() {
        let provider = WinSettingsSearchProvider {
            items: build_available_items(None),
        };
        for text in ["环境变量", "环境 变量", "hjbl"] {
            let results = provider.query(&SearchQuery {
                text: text.into(),
                category: FileCategory::All,
                limit: 20,
            });
            assert!(
                results.iter().any(|item| item.title.contains("环境变量")),
                "{text}"
            );
            assert!(
                results
                    .windows(2)
                    .all(|pair| pair[0].score >= pair[1].score)
            );
            assert!(results.iter().all(|item| {
                item.placement == Some(SearchResultPlacement::Ranked)
                    && item.command_id.as_deref() == Some(CMD_WIN_SETTINGS_OPEN)
            }));
        }
    }
}
