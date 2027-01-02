//! Official web-search launcher extension (`<prefix>: <keyword>` -> bottom jump row).

#[cfg(feature = "ui-gpui")]
pub mod ui;

use std::sync::Arc;

use nianova_ext_sdk::{
    CommandContribution, CommandHandler, EXT_API_VERSION, ExtensionHost, ExtensionKind,
    ExtensionManifest, ExtensionStorage, HostClipboard, HostNotifier, HostShellLauncher,
    InstalledBrowserInfo, NianovaError, NianovaExtension, Permission, Result, SearchProvider,
    SearchQuery, SearchResultAction, SearchResultItem, SearchResultPlacement,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

pub const EXT_WEB_SEARCH_ID: &str = "official.web-search";
pub const CMD_WEB_SEARCH_OPEN_URL: &str = "official.web-search.open_url";
pub const CMD_WEB_SEARCH_COPY_URL: &str = "official.web-search.copy_url";
pub const SEARCH_PROVIDER_WEB_SEARCH_ID: &str = "official.web-search.search";

pub const SETTING_ENGINES_KEY: &str = "engines";
pub const SETTING_BROWSER_KEY: &str = "browser";

const SEARCH_PROVIDER_PRIORITY: i32 = 800;
const JUMP_SCORE: i64 = 9_000;
const MAX_PREFIX_LEN: usize = 16;

/// A named web search preset triggered by `<prefix>: <keyword>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchEnginePreset {
    pub id: String,
    pub prefix: String,
    pub name: String,
    pub url_template: String,
}

/// Browser choice for opening search URLs.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserMode {
    /// Follow the Windows default browser (`ShellExecuteW`).
    #[default]
    SystemDefault,
    /// An executable path discovered via `StartMenuInternet` browser discovery.
    Installed { path: String },
    /// A user-entered `.exe` path.
    Custom { path: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSearchConfig {
    pub engines: Vec<SearchEnginePreset>,
    pub browser: BrowserMode,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            engines: default_engines(),
            browser: BrowserMode::default(),
        }
    }
}

/// Built-in engine presets (`g`, `b`, `bd`, `bi`, `gh`, `zh`, `bili`).
pub fn default_engines() -> Vec<SearchEnginePreset> {
    [
        ("g", "Google", "https://www.google.com/search?q={query}"),
        ("b", "百度", "https://www.baidu.com/s?wd={query}"),
        ("bd", "百度", "https://www.baidu.com/s?wd={query}"),
        ("bi", "Bing", "https://www.bing.com/search?q={query}"),
        ("gh", "GitHub", "https://github.com/search?q={query}"),
        (
            "zh",
            "知乎",
            "https://www.zhihu.com/search?type=content&q={query}",
        ),
        (
            "bili",
            "B站",
            "https://search.bilibili.com/all?keyword={query}",
        ),
    ]
    .into_iter()
    .map(|(prefix, name, url_template)| SearchEnginePreset {
        id: format!("preset.{prefix}"),
        prefix: prefix.to_owned(),
        name: name.to_owned(),
        url_template: url_template.to_owned(),
    })
    .collect()
}

pub fn is_http_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("http://") && lower.len() > 7)
        || (lower.starts_with("https://") && lower.len() > 8)
}

fn to_json<T: Serialize>(value: &T) -> Result<serde_json::Value> {
    serde_json::to_value(value)
        .map_err(|err| NianovaError::Other(format!("serialize web-search setting failed: {err}")))
}

/// RFC 3986 percent-encoding for a query parameter value (UTF-8 bytes, space as `%20`).
pub fn percent_encode_query(keyword: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(keyword.len() + 8);
    for &byte in keyword.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push_str("%20"),
            other => {
                out.push('%');
                out.push(HEX[(other >> 4) as usize] as char);
                out.push(HEX[(other & 0x0F) as usize] as char);
            }
        }
    }
    out
}

pub fn build_search_url(template: &str, keyword: &str) -> String {
    let encoded = percent_encode_query(keyword);
    if template.contains("{query}") {
        template.replace("{query}", &encoded)
    } else {
        format!("{template}{encoded}")
    }
}

fn normalize_prefix(prefix: &str) -> Result<String> {
    let p = prefix.trim();
    if p.is_empty() || p.chars().count() > MAX_PREFIX_LEN {
        return Err(NianovaError::InvalidInput(
            "搜索前缀长度需为 1–16 个字符".into(),
        ));
    }
    if !p.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(NianovaError::InvalidInput(
            "搜索前缀只能包含英文字母或数字（不能包含冒号或空格）".into(),
        ));
    }
    Ok(p.to_ascii_lowercase())
}

fn validate_engine_fields(
    prefix: &str,
    name: &str,
    url_template: &str,
) -> Result<(String, String, String)> {
    let prefix = normalize_prefix(prefix)?;
    let name = name.trim();
    if name.is_empty() {
        return Err(NianovaError::InvalidInput("搜索引擎名称不能为空".into()));
    }
    let url_template = url_template.trim();
    if !is_http_url(url_template) {
        return Err(NianovaError::InvalidInput(
            "搜索引擎 URL 模板必须以 http:// 或 https:// 开头".into(),
        ));
    }
    Ok((prefix, name.to_owned(), url_template.to_owned()))
}

fn validate_browser_mode(mode: BrowserMode) -> Result<BrowserMode> {
    match mode {
        BrowserMode::SystemDefault => Ok(BrowserMode::SystemDefault),
        BrowserMode::Installed { path } => Ok(BrowserMode::Installed {
            path: clean_browser_exe(&path)?,
        }),
        BrowserMode::Custom { path } => Ok(BrowserMode::Custom {
            path: clean_browser_exe(&path)?,
        }),
    }
}

fn clean_browser_exe(raw: &str) -> Result<String> {
    let path = raw.trim();
    let is_exe = std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if path.is_empty() || !is_exe {
        return Err(NianovaError::InvalidInput(
            "浏览器路径必须是有效的 .exe 可执行文件路径".into(),
        ));
    }
    Ok(path.to_owned())
}

/// Parses a configured prefix followed by an ASCII or fullwidth colon and an optional keyword.
/// An ASCII colon without a separating space also preserves paths, URLs, and search filters.
pub fn parse_prefixed_query<'a>(
    text: &str,
    engines: &'a [SearchEnginePreset],
) -> Option<(&'a SearchEnginePreset, String)> {
    let s = text.trim_start();
    let mut colon = None;
    for (idx, ch) in s.char_indices() {
        if ch == ':' || ch == '：' {
            let is_fullwidth = ch == '：';
            colon = Some((idx, ch.len_utf8(), is_fullwidth));
            break;
        }
        if ch.is_whitespace() {
            return None;
        }
    }
    let (colon_idx, colon_len, is_fullwidth) = colon?;
    let prefix = &s[..colon_idx];
    if prefix.is_empty() {
        return None;
    }
    let rest = &s[colon_idx + colon_len..];
    if !is_fullwidth && rest.chars().next().is_some_and(|ch| !ch.is_whitespace()) {
        if rest.starts_with('\\') || rest.starts_with('/') {
            return None;
        }
        if ["ext", "type", "is", "in", "path", "dm", "modified", "size"]
            .iter()
            .any(|filter| prefix.eq_ignore_ascii_case(filter))
        {
            return None;
        }
    }
    let engine = engines
        .iter()
        .find(|e| e.prefix.eq_ignore_ascii_case(prefix))?;
    Some((engine, rest.trim().to_owned()))
}

fn normalize_path_key(path: &str) -> String {
    path.trim()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn path_display_fallback(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

fn load_config(storage: &dyn ExtensionStorage) -> WebSearchConfig {
    let defaults = WebSearchConfig::default();
    let engines = match storage.get_setting_json(SETTING_ENGINES_KEY) {
        Ok(Some(value)) => serde_json::from_value::<Vec<SearchEnginePreset>>(value)
            .ok()
            .map(|list| {
                let mut cleaned: Vec<SearchEnginePreset> = Vec::with_capacity(list.len());
                for item in list {
                    if let Ok((prefix, name, url_template)) =
                        validate_engine_fields(&item.prefix, &item.name, &item.url_template)
                    {
                        if cleaned.iter().any(|e| e.prefix == prefix) {
                            continue;
                        }
                        cleaned.push(SearchEnginePreset {
                            id: item.id,
                            prefix,
                            name,
                            url_template,
                        });
                    }
                }
                cleaned
            })
            .unwrap_or_else(|| defaults.engines.clone()),
        _ => defaults.engines.clone(),
    };
    let browser = storage
        .get_setting_json(SETTING_BROWSER_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value::<BrowserMode>(v).ok())
        .and_then(|mode| validate_browser_mode(mode).ok())
        .unwrap_or(BrowserMode::SystemDefault);
    WebSearchConfig { engines, browser }
}

/// Shared state backing the web-search provider, command handlers, and settings panel.
pub struct WebSearchService {
    config: RwLock<WebSearchConfig>,
    launcher: RwLock<Option<Arc<dyn HostShellLauncher>>>,
    browsers: RwLock<Vec<InstalledBrowserInfo>>,
}

impl Default for WebSearchService {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSearchService {
    pub fn new() -> Self {
        Self {
            config: RwLock::new(WebSearchConfig::default()),
            launcher: RwLock::new(None),
            browsers: RwLock::new(Vec::new()),
        }
    }

    pub fn config(&self) -> WebSearchConfig {
        self.config.read().clone()
    }

    pub fn load_from_storage(&self, storage: &dyn ExtensionStorage) {
        *self.config.write() = load_config(storage);
    }

    pub fn set_launcher(&self, launcher: Option<Arc<dyn HostShellLauncher>>) {
        *self.launcher.write() = launcher;
        self.refresh_browsers();
    }

    pub fn refresh_browsers(&self) {
        let launcher = self.launcher.read().clone();
        if let Some(launcher) = launcher {
            *self.browsers.write() = launcher.list_browsers();
        }
    }

    pub fn browsers(&self) -> Vec<InstalledBrowserInfo> {
        self.browsers.read().clone()
    }

    pub fn browser_label(&self, mode: &BrowserMode) -> String {
        match mode {
            BrowserMode::SystemDefault => "系统默认浏览器".into(),
            BrowserMode::Installed { path } | BrowserMode::Custom { path } => {
                let key = normalize_path_key(path);
                self.browsers
                    .read()
                    .iter()
                    .find(|b| normalize_path_key(&b.executable) == key)
                    .map(|b| b.name.clone())
                    .or_else(|| path_display_fallback(path))
                    .unwrap_or_else(|| "自定义浏览器".into())
            }
        }
    }

    pub fn browser_executable_arg(&self) -> Option<String> {
        match &self.config.read().browser {
            BrowserMode::SystemDefault => None,
            BrowserMode::Installed { path } | BrowserMode::Custom { path } => Some(path.clone()),
        }
    }

    pub fn set_browser(&self, mode: BrowserMode, storage: &dyn ExtensionStorage) -> Result<()> {
        let mode = validate_browser_mode(mode)?;
        storage.set_setting_json(SETTING_BROWSER_KEY, to_json(&mode)?)?;
        self.config.write().browser = mode;
        Ok(())
    }

    pub fn add_engine(
        &self,
        prefix: &str,
        name: &str,
        url_template: &str,
        storage: &dyn ExtensionStorage,
    ) -> Result<()> {
        let (prefix, name, url_template) = validate_engine_fields(prefix, name, url_template)?;
        let mut next = self.config.read().engines.clone();
        if next.iter().any(|e| e.prefix.eq_ignore_ascii_case(&prefix)) {
            return Err(NianovaError::Conflict(format!("前缀 “{prefix}” 已被使用")));
        }
        let mut id = format!("custom.{prefix}");
        if next.iter().any(|e| e.id == id) {
            id = format!("custom.{prefix}.{}", next.len() + 1);
        }
        next.push(SearchEnginePreset {
            id,
            prefix,
            name,
            url_template,
        });
        storage.set_setting_json(SETTING_ENGINES_KEY, to_json(&next)?)?;
        self.config.write().engines = next;
        Ok(())
    }

    pub fn update_engine(
        &self,
        index: usize,
        prefix: &str,
        name: &str,
        url_template: &str,
        storage: &dyn ExtensionStorage,
    ) -> Result<()> {
        let (prefix, name, url_template) = validate_engine_fields(prefix, name, url_template)?;
        let mut next = self.config.read().engines.clone();
        if index >= next.len() {
            return Err(NianovaError::NotFound("未找到要修改的搜索引擎".into()));
        }
        if next
            .iter()
            .enumerate()
            .any(|(i, e)| i != index && e.prefix.eq_ignore_ascii_case(&prefix))
        {
            return Err(NianovaError::Conflict(format!("前缀 “{prefix}” 已被使用")));
        }
        next[index].prefix = prefix;
        next[index].name = name;
        next[index].url_template = url_template;
        storage.set_setting_json(SETTING_ENGINES_KEY, to_json(&next)?)?;
        self.config.write().engines = next;
        Ok(())
    }

    pub fn remove_engine(&self, index: usize, storage: &dyn ExtensionStorage) -> Result<()> {
        let mut next = self.config.read().engines.clone();
        if index >= next.len() {
            return Err(NianovaError::NotFound("未找到要删除的搜索引擎".into()));
        }
        next.remove(index);
        storage.set_setting_json(SETTING_ENGINES_KEY, to_json(&next)?)?;
        self.config.write().engines = next;
        Ok(())
    }

    pub fn reset_engines(&self, storage: &dyn ExtensionStorage) -> Result<()> {
        let defaults = default_engines();
        storage.set_setting_json(SETTING_ENGINES_KEY, to_json(&defaults)?)?;
        self.config.write().engines = defaults;
        Ok(())
    }

    fn jump_item(
        &self,
        engine: &SearchEnginePreset,
        keyword: &str,
        cfg: &WebSearchConfig,
    ) -> SearchResultItem {
        let url = build_search_url(&engine.url_template, keyword);
        let browser_label = self.browser_label(&cfg.browser);
        let lower_prefix = engine.prefix.to_ascii_lowercase();
        let action_id_base = format!("web-search.{lower_prefix}");
        SearchResultItem {
            id: format!("web-search:{lower_prefix}"),
            title: format!("使用 {} 搜索 “{keyword}”", engine.name),
            subtitle: format!("{browser_label} · {url}"),
            kind_label: "网页搜索".into(),
            icon_key: Some("search".into()),
            file_entry: None,
            command_id: Some(CMD_WEB_SEARCH_OPEN_URL.into()),
            payload: Some(url.clone()),
            score: JUMP_SCORE,
            is_top_row: false,
            source_name: "网页搜索".into(),
            placement: Some(SearchResultPlacement::Bottom),
            secondary_actions: vec![
                SearchResultAction {
                    id: format!("{action_id_base}.open"),
                    label: "在浏览器中打开".into(),
                    command_id: CMD_WEB_SEARCH_OPEN_URL.into(),
                    payload: Some(url.clone()),
                    is_danger: false,
                },
                SearchResultAction {
                    id: format!("{action_id_base}.copy"),
                    label: "复制搜索链接".into(),
                    command_id: CMD_WEB_SEARCH_COPY_URL.into(),
                    payload: Some(url),
                    is_danger: false,
                },
            ],
        }
    }

    fn hint_item(&self, engine: &SearchEnginePreset, cfg: &WebSearchConfig) -> SearchResultItem {
        SearchResultItem {
            id: format!("web-search:{}", engine.prefix.to_ascii_lowercase()),
            title: format!(
                "继续输入关键词（如 {}: rust），按回车跳转 {} 搜索",
                engine.prefix, engine.name
            ),
            subtitle: format!(
                "{} · {}",
                self.browser_label(&cfg.browser),
                engine.url_template
            ),
            kind_label: "网页搜索".into(),
            icon_key: Some("search".into()),
            file_entry: None,
            command_id: None,
            payload: None,
            score: JUMP_SCORE,
            is_top_row: false,
            source_name: "网页搜索".into(),
            placement: Some(SearchResultPlacement::Bottom),
            secondary_actions: Vec::new(),
        }
    }
}

struct WebSearchProvider {
    service: Arc<WebSearchService>,
}

impl SearchProvider for WebSearchProvider {
    fn id(&self) -> &str {
        SEARCH_PROVIDER_WEB_SEARCH_ID
    }

    fn priority(&self) -> i32 {
        SEARCH_PROVIDER_PRIORITY
    }

    fn query(&self, query: &SearchQuery) -> Vec<SearchResultItem> {
        let cfg = self.service.config();
        let Some((engine, keyword)) = parse_prefixed_query(&query.text, &cfg.engines) else {
            return Vec::new();
        };
        if keyword.is_empty() {
            vec![self.service.hint_item(engine, &cfg)]
        } else {
            vec![self.service.jump_item(engine, &keyword, &cfg)]
        }
    }
}

struct WebSearchOpenHandler {
    service: Arc<WebSearchService>,
}

impl CommandHandler for WebSearchOpenHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        let url = payload
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| NianovaError::InvalidInput("missing search URL".into()))?;
        if !is_http_url(url) {
            return Err(NianovaError::InvalidInput(
                "only http:// or https:// URLs are allowed".into(),
            ));
        }
        let launcher = self
            .service
            .launcher
            .read()
            .clone()
            .ok_or_else(|| NianovaError::Platform("shell launcher unavailable".into()))?;
        let browser_exe = self.service.browser_executable_arg();
        launcher.open_url(url, browser_exe.as_deref())
    }
}

struct WebSearchCopyHandler {
    clipboard: Option<Arc<dyn HostClipboard>>,
    notifier: Arc<dyn HostNotifier>,
}

impl CommandHandler for WebSearchCopyHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        let url = payload
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| NianovaError::InvalidInput("missing search URL".into()))?;
        let clipboard = self.clipboard.as_ref().ok_or_else(|| {
            NianovaError::PermissionDenied("clipboard write service unavailable".into())
        })?;
        clipboard.write_text(url)?;
        self.notifier.notify("已复制搜索链接");
        Ok(())
    }
}

/// Official web search extension.
pub struct WebSearchExtension {
    manifest: ExtensionManifest,
    service: Arc<WebSearchService>,
}

impl Default for WebSearchExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSearchExtension {
    pub fn new() -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_WEB_SEARCH_ID.into(),
                display_name: "网页搜索".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialExtension,
                description: "输入 g: 关键词 等显式前缀，在搜索结果底部生成浏览器跳转项。".into(),
                icon_key: Some("search".into()),
                permissions: vec![
                    Permission::FileOps,
                    Permission::Storage,
                    Permission::ClipboardWrite,
                ],
                can_disable: true,
                default_enabled: true,
            },
            service: Arc::new(WebSearchService::new()),
        }
    }

    pub fn service(&self) -> Arc<WebSearchService> {
        Arc::clone(&self.service)
    }
}

impl NianovaExtension for WebSearchExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        self.service.load_from_storage(host.storage());
        self.service.set_launcher(host.shell_launcher().ok());

        host.register_command(CommandContribution {
            id: CMD_WEB_SEARCH_OPEN_URL.into(),
            title: "打开网页搜索链接".into(),
            description: "在指定或系统默认浏览器中打开编码后的搜索 URL".into(),
            handler: Arc::new(WebSearchOpenHandler {
                service: Arc::clone(&self.service),
            }),
        })?;
        host.register_command(CommandContribution {
            id: CMD_WEB_SEARCH_COPY_URL.into(),
            title: "复制搜索链接".into(),
            description: "将搜索 URL 复制到剪贴板".into(),
            handler: Arc::new(WebSearchCopyHandler {
                clipboard: host.clipboard().ok(),
                notifier: host.notifier(),
            }),
        })?;
        host.register_search_provider(Arc::new(WebSearchProvider {
            service: Arc::clone(&self.service),
        }))?;
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {
        self.service.set_launcher(None);
    }

    fn on_settings_changed(&self, host: &dyn ExtensionHost) {
        self.service.load_from_storage(host.storage());
        if host.shell_launcher().is_ok() {
            self.service.refresh_browsers();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_templates_encode_queries_with_or_without_placeholder() {
        for template in ["https://example.com/?q={query}", "https://example.com/?q="] {
            assert_eq!(
                build_search_url(template, "a +中"),
                "https://example.com/?q=a%20%2B%E4%B8%AD"
            );
        }
        assert!(validate_engine_fields("g", "Example", "file:///example").is_err());
    }

    #[test]
    fn configured_trigger_preserves_reserved_filters_and_paths() {
        let engines = ["g", "ext", "c"].map(|prefix| SearchEnginePreset {
            id: prefix.into(),
            prefix: prefix.into(),
            name: prefix.into(),
            url_template: "https://example.com/?q={query}".into(),
        });
        for input in ["G: rust", "g:rust", "g：rust"] {
            let (engine, keyword) = parse_prefixed_query(input, &engines).unwrap();
            assert_eq!(engine.prefix, "g");
            assert_eq!(keyword, "rust");
        }
        for input in ["ext:rs", r"C:\rust", "unsupported:rust"] {
            assert!(parse_prefixed_query(input, &engines).is_none(), "{input}");
        }
    }
}
