//! Phase B2 acceptance tests for the official web-search extension.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nianova_ext_sdk::{
    BlobRef, CommandContribution, ContextActionContribution, ExtBlobBucket, ExtensionHost,
    ExtensionStorage, FileCategory, HostCapability, HostClipboard, HostFileReader, HostNotifier,
    HostShellLauncher, HostThumbnailProvider, HotkeyContribution, InstalledBrowserInfo,
    NianovaError, NianovaExtension, PreviewProvider, Result, SearchProvider, SearchQuery,
    SearchResultItem, SearchResultPlacement, SettingField, TrayEntryContribution,
};
use nianova_ext_web_search::{
    BrowserMode, CMD_WEB_SEARCH_COPY_URL, CMD_WEB_SEARCH_OPEN_URL, EXT_WEB_SEARCH_ID,
    SEARCH_PROVIDER_WEB_SEARCH_ID, SETTING_BROWSER_KEY, SETTING_ENGINES_KEY, SearchEnginePreset,
    WebSearchExtension, WebSearchService, build_search_url, is_http_url, parse_prefixed_query,
    percent_encode_query,
};

#[derive(Default)]
struct MemStorage {
    values: Mutex<HashMap<String, serde_json::Value>>,
}

impl ExtensionStorage for MemStorage {
    fn get_setting_json(&self, key: &str) -> Result<Option<serde_json::Value>> {
        Ok(self.values.lock().unwrap().get(key).cloned())
    }
    fn set_setting_json(&self, key: &str, value: serde_json::Value) -> Result<()> {
        self.values.lock().unwrap().insert(key.to_owned(), value);
        Ok(())
    }
    fn remove_setting(&self, key: &str) -> Result<()> {
        self.values.lock().unwrap().remove(key);
        Ok(())
    }
    fn put_blob(&self, _bucket: ExtBlobBucket, _key: &str, _bytes: &[u8]) -> Result<BlobRef> {
        unimplemented!("unused")
    }
    fn get_blob(&self, _blob: &BlobRef) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn delete_blob(&self, _blob: &BlobRef) -> Result<()> {
        Ok(())
    }
}

struct RecordingClipboard {
    written: Mutex<Vec<String>>,
}
impl HostClipboard for RecordingClipboard {
    fn write_text(&self, text: &str) -> Result<()> {
        self.written.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

struct NullNotifier;
impl HostNotifier for NullNotifier {
    fn notify(&self, _message: &str) {}
}

#[derive(Default)]
struct RecordingLauncher {
    urls: Mutex<Vec<(String, Option<String>)>>,
}

impl HostShellLauncher for RecordingLauncher {
    fn open_shell_target(&self, _t: &str, _a: Option<&str>, _e: bool) -> Result<()> {
        Ok(())
    }
    fn open_url(&self, url: &str, browser_exe: Option<&str>) -> Result<()> {
        self.urls
            .lock()
            .unwrap()
            .push((url.to_owned(), browser_exe.map(str::to_owned)));
        Ok(())
    }
    fn list_browsers(&self) -> Vec<InstalledBrowserInfo> {
        vec![InstalledBrowserInfo {
            id: "custom-browser".into(),
            name: "Custom Browser".into(),
            executable: r"C:\browsers\chrome.exe".into(),
        }]
    }
    fn system_tool_exists(&self, _rel: &str) -> bool {
        true
    }
}

struct MockHost {
    storage: MemStorage,
    launcher: Option<Arc<dyn HostShellLauncher>>,
    clipboard: Arc<RecordingClipboard>,
    commands: Vec<CommandContribution>,
    providers: Vec<Arc<dyn SearchProvider>>,
}

impl MockHost {
    fn new(launcher: Option<Arc<dyn HostShellLauncher>>) -> Self {
        Self {
            storage: MemStorage::default(),
            launcher,
            clipboard: Arc::new(RecordingClipboard {
                written: Mutex::new(Vec::new()),
            }),
            commands: Vec::new(),
            providers: Vec::new(),
        }
    }

    fn find_command(&self, id: &str) -> Arc<dyn nianova_ext_sdk::CommandHandler> {
        self.commands
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("command {id} not registered"))
            .handler
            .clone()
    }

    fn provider(&self) -> Arc<dyn SearchProvider> {
        assert_eq!(self.providers.len(), 1);
        assert_eq!(self.providers[0].id(), SEARCH_PROVIDER_WEB_SEARCH_ID);
        Arc::clone(&self.providers[0])
    }

    fn query(&self, text: &str) -> Vec<SearchResultItem> {
        self.provider().query(&SearchQuery {
            text: text.to_owned(),
            category: FileCategory::All,
            limit: 10,
        })
    }
}

impl ExtensionHost for MockHost {
    fn extension_id(&self) -> &str {
        EXT_WEB_SEARCH_ID
    }
    fn register_command(&mut self, contribution: CommandContribution) -> Result<()> {
        self.commands.push(contribution);
        Ok(())
    }
    fn register_hotkey(&mut self, _contribution: HotkeyContribution) -> Result<()> {
        Ok(())
    }
    fn register_search_provider(&mut self, provider: Arc<dyn SearchProvider>) -> Result<()> {
        self.providers.push(provider);
        Ok(())
    }
    fn register_context_action(&mut self, _contribution: ContextActionContribution) -> Result<()> {
        Ok(())
    }
    fn register_preview_provider(&mut self, _provider: Arc<dyn PreviewProvider>) -> Result<()> {
        Ok(())
    }
    fn register_tray_entry(&mut self, _contribution: TrayEntryContribution) -> Result<()> {
        Ok(())
    }
    fn register_settings_schema(&mut self, _fields: Vec<SettingField>) -> Result<()> {
        Ok(())
    }
    fn claim_capability(&mut self, _capability: HostCapability) -> Result<()> {
        Ok(())
    }
    fn storage(&self) -> &dyn ExtensionStorage {
        &self.storage
    }
    fn clipboard(&self) -> Result<Arc<dyn HostClipboard>> {
        Ok(self.clipboard.clone())
    }
    fn file_reader(&self) -> Result<Arc<dyn HostFileReader>> {
        Err(NianovaError::Platform("unused".into()))
    }
    fn thumbnail_provider(&self) -> Result<Arc<dyn HostThumbnailProvider>> {
        Err(NianovaError::Platform("unused".into()))
    }
    fn shell_launcher(&self) -> Result<Arc<dyn HostShellLauncher>> {
        self.launcher
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| NianovaError::Platform("no launcher".into()))
    }
    fn notifier(&self) -> Arc<dyn HostNotifier> {
        Arc::new(NullNotifier)
    }
    fn emit_command(&self, _command_id: &str, _payload: Option<&str>) -> Result<()> {
        Ok(())
    }
}

#[test]
fn web_search_configured_colon_prefix_triggers_with_or_without_space() {
    let ext = WebSearchExtension::new();
    let launcher = Arc::new(RecordingLauncher::default());
    let mut host = MockHost::new(Some(launcher));
    ext.activate(&mut host).unwrap();

    for (q, keyword) in [
        ("g: rust", "rust"),
        ("g：rust", "rust"),
        ("g:rust", "rust"),
        ("g： 天气", "天气"),
        ("G:Rust", "Rust"),
        ("G： 你好", "你好"),
        ("g:rust extra", "rust extra"),
    ] {
        let config = ext.service().config();
        let (engine, parsed) = parse_prefixed_query(q, &config.engines).unwrap();
        assert_eq!(engine.name, "Google", "{q}");
        assert_eq!(parsed, keyword, "{q}");
        let items = host.query(q);
        assert_eq!(items.len(), 1, "{q}: expected 1 item, got {items:?}");
        let item = &items[0];
        assert_eq!(item.placement, Some(SearchResultPlacement::Bottom), "{q}");
        assert_eq!(
            item.command_id.as_deref(),
            Some(CMD_WEB_SEARCH_OPEN_URL),
            "{q}"
        );
        assert!(!item.is_top_row, "{q}");
        assert_eq!(
            item.payload.as_deref(),
            Some(build_search_url(&engine.url_template, keyword).as_str()),
            "{q}"
        );
    }
    assert_eq!(
        host.query("g: rust")[0].payload.as_deref(),
        Some("https://www.google.com/search?q=rust")
    );
    assert_eq!(
        host.query("G： 你好")[0].payload.as_deref(),
        Some("https://www.google.com/search?q=%E4%BD%A0%E5%A5%BD")
    );

    let config = ext.service().config();
    for q in [
        "rust",
        "g : rust",
        "foo:bar",
        ": rust",
        "g=rust",
        r"G:\work",
        "g:/dir",
        r"c:\Users",
        "http://example.com",
        "https://a.b",
        "ext:pdf",
        "type:doc",
        "is:folder",
        "in:src",
        "path:docs",
        "dm:today",
        "modified:today",
        "size:>10mb",
        "EXT:pdf",
    ] {
        assert!(parse_prefixed_query(q, &config.engines).is_none(), "{q}");
        assert!(
            host.query(q).is_empty(),
            "query {q:?} must NOT trigger web-search: {:?}",
            host.query(q)
        );
    }

    // Bare prefix without keyword returns 1 Bottom hint item without command_id.
    for q in ["g:", "g: ", "g:   ", "g：", "g： "] {
        let (engine, keyword) = parse_prefixed_query(q, &config.engines).unwrap();
        assert_eq!(engine.name, "Google", "{q}");
        assert!(keyword.is_empty(), "{q}");
        let items = host.query(q);
        assert_eq!(items.len(), 1, "{q}: expected 1 hint item: {items:?}");
        assert_eq!(items[0].placement, Some(SearchResultPlacement::Bottom));
        assert!(
            items[0].command_id.is_none(),
            "{q}: hint must have no command_id"
        );
        assert!(items[0].payload.is_none(), "{q}: hint must have no payload");
        assert_eq!(
            items[0].title, "继续输入关键词（如 g: rust），按回车跳转 Google 搜索",
            "{q}"
        );
        assert!(items[0].secondary_actions.is_empty());
    }
}

#[test]
fn web_search_reserved_ascii_filters_win_over_configured_prefixes() {
    for (prefix, value) in [
        ("ext", "pdf"),
        ("type", "doc"),
        ("is", "folder"),
        ("in", "src"),
        ("path", "docs"),
        ("dm", "today"),
        ("modified", "today"),
        ("size", ">10mb"),
    ] {
        let engines = [SearchEnginePreset {
            id: prefix.into(),
            prefix: prefix.into(),
            name: prefix.into(),
            url_template: "https://example.com/?q={query}".into(),
        }];
        let filter = format!("{}:{value}", prefix.to_ascii_uppercase());
        assert!(
            parse_prefixed_query(&filter, &engines).is_none(),
            "{filter}"
        );
        for query in [format!("{prefix}: {value}"), format!("{prefix}：{value}")] {
            let (engine, keyword) = parse_prefixed_query(&query, &engines).unwrap();
            assert_eq!(engine.prefix, prefix, "{query}");
            assert_eq!(keyword, value, "{query}");
        }
    }
}

#[test]
fn web_search_url_percent_encoding_and_templates() {
    assert_eq!(
        percent_encode_query("中文 a&b+c?d=1"),
        "%E4%B8%AD%E6%96%87%20a%26b%2Bc%3Fd%3D1"
    );
    assert_eq!(percent_encode_query("Az09-_.~"), "Az09-_.~");
    assert_eq!(percent_encode_query("a b"), "a%20b");

    assert_eq!(
        build_search_url("https://example.com/?q={query}&t={query}", "a b"),
        "https://example.com/?q=a%20b&t=a%20b"
    );
    assert_eq!(
        build_search_url("https://example.com/search?x=", "k&v"),
        "https://example.com/search?x=k%26v"
    );

    // End-to-end custom engine URL encoding through provider payload.
    let service = Arc::new(WebSearchService::new());
    let storage = MemStorage::default();
    service
        .add_engine(
            "ddg",
            "DuckDuckGo",
            "https://duckduckgo.com/?q={query}",
            &storage,
        )
        .unwrap();

    let preset = SearchEnginePreset {
        id: "t".into(),
        prefix: "t".into(),
        name: "T".into(),
        url_template: "https://example.com/s?q={query}".into(),
    };
    let engines = vec![preset];
    let (_, kw) = parse_prefixed_query("t: C++ & Rust?", &engines).unwrap();
    assert_eq!(kw, "C++ & Rust?");
    assert_eq!(
        build_search_url(&engines[0].url_template, &kw),
        "https://example.com/s?q=C%2B%2B%20%26%20Rust%3F"
    );

    assert!(is_http_url("http://example.com") && is_http_url("HTTPS://example.com/x"));
    assert!(!is_http_url("file:///x") && !is_http_url("http://") && !is_http_url("https://"));
}

#[test]
fn web_search_engine_and_template_validation() {
    let service = WebSearchService::new();
    let storage = MemStorage::default();
    let original_count = service.config().engines.len();

    for bad_url in [
        "file:///C:/search?q={query}",
        "javascript:alert({query})",
        "ftp://example.com/{query}",
        "http://",
        "https://",
        "not-a-url",
        "",
        "   ",
    ] {
        assert!(
            service
                .add_engine("xbad", "Bad", bad_url, &storage)
                .is_err(),
            "template must be rejected: {bad_url:?}"
        );
    }
    assert_eq!(service.config().engines.len(), original_count);
    assert!(
        storage
            .get_setting_json(SETTING_ENGINES_KEY)
            .unwrap()
            .is_none()
    );

    for bad_prefix in [
        "",
        " ",
        "g:",
        "a b",
        "中文",
        "with-dash",
        "this_prefix_is_way_too_long",
    ] {
        assert!(
            service
                .add_engine(
                    bad_prefix,
                    "Name",
                    "https://example.com/?q={query}",
                    &storage
                )
                .is_err(),
            "prefix must be rejected: {bad_prefix:?}"
        );
    }
    // Duplicate prefix (case-insensitive) conflicts.
    assert!(
        service
            .add_engine("G", "Dup", "https://example.com/?q={query}", &storage)
            .is_err()
    );
    // Empty name rejected.
    assert!(
        service
            .add_engine("okp", "   ", "https://example.com/?q={query}", &storage)
            .is_err()
    );

    // Valid engine normalizes prefix case and persists; duplicate id/prefix update guarded.
    service
        .add_engine(
            "DDG",
            "DuckDuckGo",
            "https://duckduckgo.com/?q={query}",
            &storage,
        )
        .unwrap();
    let cfg = service.config();
    let added = cfg.engines.last().unwrap();
    assert_eq!(added.prefix, "ddg");
    let idx = cfg.engines.len() - 1;
    assert!(
        service
            .update_engine(
                idx,
                "g",
                "Clash",
                "https://example.com/?q={query}",
                &storage
            )
            .is_err(),
        "cannot rename to another engine's prefix"
    );
    assert!(
        service
            .update_engine(
                999,
                "zz",
                "Missing",
                "https://example.com/?q={query}",
                &storage
            )
            .is_err()
    );
    assert!(service.remove_engine(999, &storage).is_err());
    assert!(service.remove_engine(idx, &storage).is_ok());
    assert!(!service.config().engines.iter().any(|e| e.prefix == "ddg"));

    service
        .add_engine("temp", "Temp", "https://example.com/?q={query}", &storage)
        .unwrap();
    service.reset_engines(&storage).unwrap();
    assert_eq!(service.config().engines.len(), original_count);
}

#[test]
fn web_search_browser_modes_routing_and_custom_path_validation() {
    let ext = WebSearchExtension::new();
    let launcher = Arc::new(RecordingLauncher::default());
    let mut host = MockHost::new(Some(launcher.clone()));
    ext.activate(&mut host).unwrap();
    let service = ext.service();
    let open = host.find_command(CMD_WEB_SEARCH_OPEN_URL);

    // SystemDefault -> browser_exe = None.
    service
        .set_browser(BrowserMode::SystemDefault, &host.storage)
        .unwrap();
    open.execute(Some("https://example.com/?q=rust")).unwrap();
    assert_eq!(
        launcher.urls.lock().unwrap().last().unwrap(),
        &("https://example.com/?q=rust".to_owned(), None)
    );

    // Installed -> browser_exe = Some(path). Use path matching mock list_browsers to also check label.
    let installed = BrowserMode::Installed {
        path: r"C:\browsers\chrome.exe".to_owned(),
    };
    service
        .set_browser(installed.clone(), &host.storage)
        .unwrap();
    open.execute(Some("https://example.com/?q=rust")).unwrap();
    assert_eq!(
        launcher.urls.lock().unwrap().last().unwrap(),
        &(
            "https://example.com/?q=rust".to_owned(),
            Some(r"C:\browsers\chrome.exe".to_owned())
        )
    );
    assert_eq!(service.browser_label(&installed), "Custom Browser");

    // Custom -> browser_exe = Some(path), case-insensitive .EXE accepted and whitespace trimmed.
    service
        .set_browser(
            BrowserMode::Custom {
                path: r"  C:\browsers\Other.EXE  ".to_owned(),
            },
            &host.storage,
        )
        .unwrap();
    let custom_expected = BrowserMode::Custom {
        path: r"C:\browsers\Other.EXE".to_owned(),
    };
    assert_eq!(service.config().browser, custom_expected);
    open.execute(Some("https://example.com/?q=a")).unwrap();
    assert_eq!(
        launcher.urls.lock().unwrap().last().unwrap(),
        &(
            "https://example.com/?q=a".to_owned(),
            Some(r"C:\browsers\Other.EXE".to_owned())
        )
    );

    // Non-.exe custom or installed paths rejected and DO NOT overwrite existing config/storage.
    let before_browser = service.config().browser.clone();
    let before_stored = host.storage.get_setting_json(SETTING_BROWSER_KEY).unwrap();
    for bad in [
        BrowserMode::Custom {
            path: r"C:\browsers\chrome.bat".into(),
        },
        BrowserMode::Custom {
            path: r"C:\browsers\chrome.txt".into(),
        },
        BrowserMode::Custom { path: "".into() },
        BrowserMode::Custom { path: "cmd".into() },
        BrowserMode::Installed {
            path: r"C:\browsers\chrome.lnk".into(),
        },
    ] {
        assert!(
            service.set_browser(bad, &host.storage).is_err(),
            "must reject non-exe browser"
        );
        assert_eq!(service.config().browser, before_browser);
        assert_eq!(
            host.storage.get_setting_json(SETTING_BROWSER_KEY).unwrap(),
            before_stored
        );
    }

    // Open handler refuses non-http(s) URLs and never calls launcher.
    let count_before = launcher.urls.lock().unwrap().len();
    for bad in [
        "file:///C:/Windows/notepad.exe",
        "javascript:alert(1)",
        "ftp://x",
        "",
    ] {
        assert!(
            open.execute(Some(bad)).is_err(),
            "handler must reject {bad:?}"
        );
    }
    assert!(open.execute(None).is_err());
    assert_eq!(launcher.urls.lock().unwrap().len(), count_before);

    // Copy command writes URL to clipboard.
    let copy = host.find_command(CMD_WEB_SEARCH_COPY_URL);
    copy.execute(Some("https://example.com/?q=1")).unwrap();
    assert_eq!(
        host.clipboard.written.lock().unwrap().as_slice(),
        &["https://example.com/?q=1".to_owned()]
    );
}

#[test]
fn web_search_config_persistence_roundtrip_and_sanitization() {
    let storage = MemStorage::default();
    let s1 = WebSearchService::new();
    s1.add_engine(
        "ddg",
        "DuckDuckGo",
        "https://duckduckgo.com/?q={query}",
        &storage,
    )
    .unwrap();
    s1.update_engine(
        0,
        "gg",
        "GoogleCustom",
        "https://www.google.com/search?q={query}",
        &storage,
    )
    .unwrap();
    let mode = BrowserMode::Custom {
        path: r"D:\Tools\MyBrowser.exe".into(),
    };
    s1.set_browser(mode.clone(), &storage).unwrap();

    // Fresh service reads back identical engines and browser mode.
    let s2 = WebSearchService::new();
    s2.load_from_storage(&storage);
    assert_eq!(s2.config(), s1.config());
    assert_eq!(s2.config().browser, mode);

    // Extension reactivation also restores persisted settings from host storage.
    let ext = WebSearchExtension::new();
    let mut host = MockHost::new(Some(Arc::new(RecordingLauncher::default())));
    for (k, v) in storage.values.lock().unwrap().clone() {
        host.storage.set_setting_json(&k, v).unwrap();
    }
    ext.activate(&mut host).unwrap();
    assert_eq!(ext.service().config(), s1.config());
    let items = host.query("ddg: rust");
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].payload.as_deref(),
        Some("https://duckduckgo.com/?q=rust")
    );

    // Sanitization on load: javascript template and non-.exe browser stored directly are rejected on load.
    let corrupt = MemStorage::default();
    corrupt
        .set_setting_json(
            SETTING_ENGINES_KEY,
            serde_json::json!([
                {"id":"a","prefix":"ok","name":"OK","url_template":"https://example.com/?q={query}"},
                {"id":"b","prefix":"evil","name":"Evil","url_template":"javascript:alert(1)"},
                {"id":"c","prefix":"OK","name":"DupCase","url_template":"https://other.example.com/?q={query}"}
            ]),
        )
        .unwrap();
    corrupt
        .set_setting_json(
            SETTING_BROWSER_KEY,
            serde_json::json!({"custom": {"path": "C:\\tools\\run.bat"}}),
        )
        .unwrap();
    let s3 = WebSearchService::new();
    s3.load_from_storage(&corrupt);
    assert_eq!(
        s3.config().engines.len(),
        1,
        "only valid engine kept: {:?}",
        s3.config()
    );
    assert_eq!(s3.config().engines[0].prefix, "ok");
    assert_eq!(s3.config().browser, BrowserMode::SystemDefault);
}

#[test]
fn web_search_enable_disable_reenable_idempotent_and_clears_launcher() {
    let ext = WebSearchExtension::new();
    let launcher = Arc::new(RecordingLauncher::default());
    let mut host = MockHost::new(Some(launcher.clone()));
    ext.activate(&mut host).unwrap();
    assert_eq!(host.commands.len(), 2);
    assert_eq!(host.providers.len(), 1);

    let stale_open = host.find_command(CMD_WEB_SEARCH_OPEN_URL);
    ext.deactivate(&mut host);
    // Old handler bound to shared service loses launcher after deactivation.
    assert!(stale_open.execute(Some("https://example.com/")).is_err());
    assert!(launcher.urls.lock().unwrap().is_empty());

    host.commands.clear();
    host.providers.clear();

    ext.activate(&mut host).unwrap();
    assert_eq!(
        host.commands.len(),
        2,
        "no duplicate commands after re-enable"
    );
    assert_eq!(
        host.providers.len(),
        1,
        "no duplicate provider after re-enable"
    );

    // Provider still returns Bottom jump item and command routes to launcher again.
    let items = host.query("b: rust");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].placement, Some(SearchResultPlacement::Bottom));
    host.find_command(CMD_WEB_SEARCH_OPEN_URL)
        .execute(items[0].payload.as_deref())
        .unwrap();
    assert_eq!(launcher.urls.lock().unwrap().len(), 1);
}
