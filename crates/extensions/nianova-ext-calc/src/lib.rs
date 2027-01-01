//! Built-in exact-decimal calculator feature for Nianova's search bar.

pub mod decimal;
pub mod expr;
#[cfg(feature = "ui-gpui")]
pub mod ui;

use std::sync::{Arc, RwLock};

use nianova_ext_sdk::{
    CommandContribution, CommandHandler, EXT_API_VERSION, ExtensionHost, ExtensionKind,
    ExtensionManifest, HostClipboard, HostNotifier, NianovaError, NianovaExtension, Permission,
    Result, SearchProvider, SearchQuery, SearchResultItem,
};

pub const EXT_CALC_ID: &str = "official.calc";
pub const CMD_CALC_COPY_RESULT: &str = "official.calc.copy_result";
pub const SEARCH_PROVIDER_CALC_ID: &str = "official.calc.search";

pub(crate) const SETTING_PRECISION_KEY: &str = "precision";
pub(crate) const SETTING_THOUSANDS_SEP_KEY: &str = "thousands_sep";
pub(crate) const DEFAULT_PRECISION: u32 = 10;
pub(crate) const MIN_PRECISION: i64 = 0;
pub(crate) const MAX_PRECISION: i64 = 18;
const CALC_PRIORITY: i32 = 1000;
const CALC_SCORE: i64 = 1_000_000_000;

#[derive(Clone, Copy, Debug)]
struct CalcConfig {
    precision: u32,
    thousands_sep: bool,
}

impl Default for CalcConfig {
    fn default() -> Self {
        Self {
            precision: DEFAULT_PRECISION,
            thousands_sep: false,
        }
    }
}

impl CalcConfig {
    fn load(host: &dyn ExtensionHost) -> Self {
        let storage = host.storage();
        let precision = storage
            .get_setting_json(SETTING_PRECISION_KEY)
            .ok()
            .flatten()
            .and_then(|v| v.as_i64())
            .map(|n| n.clamp(MIN_PRECISION, MAX_PRECISION) as u32)
            .unwrap_or(DEFAULT_PRECISION);
        let thousands_sep = storage
            .get_setting_json(SETTING_THOUSANDS_SEP_KEY)
            .ok()
            .flatten()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Self {
            precision,
            thousands_sep,
        }
    }
}

struct CalcCopyHandler {
    clipboard: Arc<dyn HostClipboard>,
    notifier: Arc<dyn HostNotifier>,
}

impl CommandHandler for CalcCopyHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        let Some(result) = payload.filter(|s| !s.is_empty()) else {
            return Err(NianovaError::InvalidInput(
                "missing calculator result to copy".into(),
            ));
        };
        self.clipboard.write_text(result)?;
        self.notifier.notify(&format!("已复制：{result}"));
        Ok(())
    }
}

struct CalcSearchProvider {
    config: Arc<RwLock<CalcConfig>>,
}

impl SearchProvider for CalcSearchProvider {
    fn id(&self) -> &str {
        SEARCH_PROVIDER_CALC_ID
    }

    fn priority(&self) -> i32 {
        CALC_PRIORITY
    }

    fn query(&self, query: &SearchQuery) -> Vec<SearchResultItem> {
        let Some(eval) = expr::evaluate_expression(&query.text) else {
            return Vec::new();
        };
        let cfg = *self
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let plain = eval.value.format(cfg.precision, false);
        let display = eval.value.format(cfg.precision, cfg.thousands_sep);

        vec![SearchResultItem {
            id: "official.calc.result".into(),
            title: format!("= {display}"),
            subtitle: eval.expression,
            kind_label: "Enter 复制".into(),
            icon_key: Some("calculator".into()),
            file_entry: None,
            command_id: Some(CMD_CALC_COPY_RESULT.into()),
            payload: Some(plain),
            score: CALC_SCORE,
            is_top_row: true,
            source_name: "计算器".into(),
            placement: None,
            secondary_actions: Vec::new(),
        }]
    }
}

/// Stateless search-bar calculator using exact base-10 arithmetic.
pub struct CalcExtension {
    manifest: ExtensionManifest,
    config: Arc<RwLock<CalcConfig>>,
}

impl Default for CalcExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl CalcExtension {
    pub fn new() -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_CALC_ID.into(),
                display_name: "计算器".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialFeature,
                description: "在搜索框内直接输入算式即时得出精确十进制结果，按 Enter 复制。".into(),
                icon_key: Some("calculator".into()),
                permissions: vec![Permission::ClipboardWrite, Permission::Storage],
                can_disable: true,
                default_enabled: true,
            },
            config: Arc::new(RwLock::new(CalcConfig::default())),
        }
    }

    fn reload_config(&self, host: &dyn ExtensionHost) {
        let next = CalcConfig::load(host);
        *self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    }
}

impl NianovaExtension for CalcExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        self.reload_config(host);
        let clipboard = host.clipboard()?;
        let notifier = host.notifier();

        host.register_command(CommandContribution {
            id: CMD_CALC_COPY_RESULT.into(),
            title: "复制计算结果".into(),
            description: "将当前计算结果写入剪贴板".into(),
            handler: Arc::new(CalcCopyHandler {
                clipboard,
                notifier,
            }),
        })?;

        host.register_search_provider(Arc::new(CalcSearchProvider {
            config: Arc::clone(&self.config),
        }))?;

        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}

    fn on_settings_changed(&self, host: &dyn ExtensionHost) {
        self.reload_config(host);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    use nianova_core::{EventBus, ExtensionManager};
    use nianova_ext_sdk::FileCategory;
    use nianova_store::{AppDataPaths, AppStorage, RunMode, SqliteAppStorage, StorageScope};
    use tempfile::TempDir;

    use super::*;

    fn eval_str(input: &str) -> Option<String> {
        expr::evaluate_expression(input).map(|e| e.value.format(DEFAULT_PRECISION, false))
    }

    #[derive(Default)]
    struct RecordingClipboard(Arc<Mutex<Vec<String>>>);

    impl HostClipboard for RecordingClipboard {
        fn write_text(&self, text: &str) -> Result<()> {
            self.0.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    #[test]
    fn exact_decimal_avoids_binary_float_errors() {
        assert_eq!(eval_str("0.1 + 0.2").as_deref(), Some("0.3"));
        assert_eq!(eval_str("1280*0.85").as_deref(), Some("1088"));
        assert_eq!(eval_str("1.005 - 0.005").as_deref(), Some("1"));
        assert_eq!(eval_str("0.3 - 0.1").as_deref(), Some("0.2"));
        assert_eq!(eval_str("1 / 3").as_deref(), Some("0.3333333333"));
        assert_eq!(
            expr::evaluate_expression("1 / 3")
                .unwrap()
                .value
                .format(2, false),
            "0.33"
        );
    }

    #[test]
    fn precedence_parentheses_percent_power_and_unicode() {
        assert_eq!(eval_str("(10 + 20) * 3 / 4").as_deref(), Some("22.5"));
        assert_eq!(eval_str("2 + 3 * 4").as_deref(), Some("14"));
        assert_eq!(eval_str("2^10").as_deref(), Some("1024"));
        assert_eq!(eval_str("2^-3").as_deref(), Some("0.125"));
        assert_eq!(eval_str("2^-3 * 8").as_deref(), Some("1"));
        assert_eq!(eval_str("-2^2 + 1").as_deref(), Some("-3"));
        assert_eq!(eval_str("-2^2").as_deref(), Some("-4"));
        assert_eq!(eval_str("(-2)^2").as_deref(), Some("4"));
        assert_eq!(eval_str("200 * 15%").as_deref(), Some("30"));
        assert_eq!(eval_str("50%").as_deref(), Some("0.5"));
        assert_eq!(eval_str("17 % 5").as_deref(), Some("2"));
        assert_eq!(eval_str("5.5 % 2").as_deref(), Some("1.5"));
        assert_eq!(eval_str("1,280 × 0.85").as_deref(), Some("1088"));
        assert_eq!(eval_str("（10＋2）÷４＝").as_deref(), Some("3"));
        assert_eq!(eval_str("= 100 - 37.5").as_deref(), Some("62.5"));
        assert_eq!(eval_str("10 * .5").as_deref(), Some("5"));

        let eval = expr::evaluate_expression("1280*0.85").unwrap();
        assert_eq!(eval.expression, "1280 × 0.85");
        assert_eq!(eval.value.format(10, true), "1,088");
    }

    #[test]
    fn ignores_non_expressions_bare_numbers_and_invalid_math() {
        for ignored in [
            "",
            "   ",
            "2026",
            "3.14",
            "(404)",
            "1280 report",
            "1280*",
            "1 +",
            "(1 + 2",
            "1 / 0",
            "5 % 0",
            "0 ^ -1",
            "2 ^ 1.5",
            "2 ^ 2000",
            "1,2 * 3",
            "1,2345 * 2",
            "季度报告",
            "100 + foo",
            "=",
        ] {
            assert_eq!(
                expr::evaluate_expression(ignored),
                None,
                "expected None for {ignored:?}"
            );
        }
    }

    #[test]
    fn calc_extension_lifecycle_copy_and_live_settings() {
        let dir = TempDir::new().unwrap();
        let storage = Arc::new(
            SqliteAppStorage::open(AppDataPaths {
                mode: RunMode::Custom,
                scope: StorageScope::User,
                root: dir.path().to_path_buf(),
            })
            .unwrap(),
        );
        let copied = Arc::new(Mutex::new(Vec::new()));
        let mut mgr = ExtensionManager::with_clipboard(
            Arc::clone(&storage) as Arc<dyn AppStorage>,
            EventBus::new(),
            Arc::new(RecordingClipboard(Arc::clone(&copied))),
        );
        mgr.register(Box::new(CalcExtension::new())).unwrap();
        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

        let providers = mgr.search_providers();
        assert_eq!(providers.len(), 1);
        let items = providers[0].query(&SearchQuery {
            text: "1280*0.85".into(),
            category: FileCategory::All,
            limit: 10,
        });
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "= 1088");
        assert_eq!(items[0].subtitle, "1280 × 0.85");
        assert!(items[0].is_top_row);
        assert_eq!(items[0].source_name, "计算器");
        assert_eq!(items[0].payload.as_deref(), Some("1088"));

        mgr.execute_command(
            items[0].command_id.as_deref().unwrap(),
            items[0].payload.as_deref(),
        )
        .unwrap();
        assert_eq!(*copied.lock().unwrap(), vec!["1088"]);

        // Live setting update: thousands separator changes title only, not copy payload.
        let ext_store = storage.for_extension(EXT_CALC_ID).unwrap();
        ext_store
            .set_setting_json(SETTING_THOUSANDS_SEP_KEY, serde_json::json!(true))
            .unwrap();
        ext_store
            .set_setting_json(SETTING_PRECISION_KEY, serde_json::json!(2))
            .unwrap();
        mgr.notify_settings_changed(EXT_CALC_ID);

        let updated = mgr.search_providers()[0].query(&SearchQuery {
            text: "10000 / 3".into(),
            category: FileCategory::All,
            limit: 10,
        });
        assert_eq!(updated[0].title, "= 3,333.33");
        assert_eq!(updated[0].payload.as_deref(), Some("3333.33"));

        // Disable removes search provider cleanly; re-enable restores it.
        mgr.set_enabled(EXT_CALC_ID, false).unwrap();
        assert!(mgr.search_providers().is_empty());
        assert!(
            mgr.execute_command(CMD_CALC_COPY_RESULT, Some("1"))
                .is_err()
        );

        mgr.set_enabled(EXT_CALC_ID, true).unwrap();
        assert_eq!(mgr.search_providers().len(), 1);
    }
}
