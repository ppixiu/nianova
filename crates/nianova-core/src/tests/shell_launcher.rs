use nianova_ext_sdk::{HostShellLauncher, InstalledBrowserInfo, NianovaError};
use parking_lot::Mutex;

use super::*;

#[derive(Default)]
struct MockShellBackend {
    calls: Mutex<Vec<(String, Option<String>, bool)>>,
    urls: Mutex<Vec<(String, Option<String>)>>,
}

impl HostShellLauncher for MockShellBackend {
    fn open_shell_target(
        &self,
        target: &str,
        args: Option<&str>,
        run_as_admin: bool,
    ) -> Result<()> {
        self.calls
            .lock()
            .push((target.to_owned(), args.map(str::to_owned), run_as_admin));
        Ok(())
    }

    fn open_url(&self, url: &str, browser_exe: Option<&str>) -> Result<()> {
        self.urls
            .lock()
            .push((url.to_owned(), browser_exe.map(str::to_owned)));
        Ok(())
    }

    fn list_browsers(&self) -> Vec<InstalledBrowserInfo> {
        vec![InstalledBrowserInfo {
            id: "edge".into(),
            name: "Microsoft Edge".into(),
            executable: r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".into(),
        }]
    }

    fn system_tool_exists(&self, rel_name: &str) -> bool {
        rel_name == "gpedit.msc"
    }
}

type ShellLauncherResult = Result<Arc<dyn HostShellLauncher>>;

struct ShellProbeExtension {
    manifest: ExtensionManifest,
    slot: Arc<Mutex<Option<ShellLauncherResult>>>,
}

impl NianovaExtension for ShellProbeExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        *self.slot.lock() = Some(host.shell_launcher());
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
}

#[test]
fn shell_launcher_without_fileops_permission_is_denied() {
    let (_dir, storage) = open_test_storage();
    let backend = Arc::new(MockShellBackend::default());
    let mut mgr = ExtensionManager::new(storage, EventBus::new()).with_shell_launcher(backend);

    let slot = Arc::new(Mutex::new(None));
    let manifest = manifest_with_permissions(
        "official.shell-denied",
        ExtensionKind::OfficialExtension,
        vec![Permission::Storage],
    );
    mgr.register(Box::new(ShellProbeExtension {
        manifest,
        slot: Arc::clone(&slot),
    }))
    .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    assert!(mgr.is_enabled("official.shell-denied"));
    let held = slot.lock().take().expect("activate ran");
    assert!(
        matches!(held, Err(NianovaError::PermissionDenied(_))),
        "missing FileOps permission must return PermissionDenied"
    );
}

#[test]
fn shell_launcher_without_backend_reports_unavailable() {
    let (_dir, storage) = open_test_storage();
    let mut mgr = ExtensionManager::new(storage, EventBus::new());
    let slot = Arc::new(Mutex::new(None));
    let manifest = manifest_with_permissions(
        "official.shell-nobackend",
        ExtensionKind::OfficialExtension,
        vec![Permission::FileOps],
    );
    mgr.register(Box::new(ShellProbeExtension {
        manifest,
        slot: Arc::clone(&slot),
    }))
    .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let held = slot.lock().take().expect("activate ran");
    assert!(
        matches!(held, Err(NianovaError::Platform(_))),
        "expected Platform error without backend"
    );
}

#[test]
fn shell_launcher_generation_isolation_on_disable_and_reenable() {
    let (_dir, storage) = open_test_storage();
    let backend = Arc::new(MockShellBackend::default());
    let mut mgr =
        ExtensionManager::new(storage, EventBus::new()).with_shell_launcher(backend.clone());

    let slot = Arc::new(Mutex::new(None));
    let id = "official.shell-ok";
    let manifest = manifest_with_permissions(
        id,
        ExtensionKind::OfficialExtension,
        vec![Permission::FileOps],
    );
    mgr.register(Box::new(ShellProbeExtension {
        manifest,
        slot: Arc::clone(&slot),
    }))
    .unwrap();
    mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());

    let first_gen = slot
        .lock()
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .cloned()
        .expect("launcher granted");

    // Active extension can use all four launcher methods.
    first_gen
        .open_shell_target("ms-settings:bluetooth", None, false)
        .unwrap();
    first_gen.open_url("https://example.com", None).unwrap();
    assert!(!first_gen.list_browsers().is_empty());
    assert!(first_gen.system_tool_exists("gpedit.msc"));
    assert_eq!(backend.calls.lock().len(), 1);
    assert_eq!(backend.urls.lock().len(), 1);

    // Disable invalidates the previously held Arc handle immediately.
    mgr.set_enabled(id, false).unwrap();
    assert!(!mgr.is_enabled(id));
    assert!(matches!(
        first_gen.open_shell_target("ms-settings:display", None, false),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(matches!(
        first_gen.open_url("https://example.org", Some("browser.exe")),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(first_gen.list_browsers().is_empty());
    assert!(!first_gen.system_tool_exists("gpedit.msc"));
    // Failed calls after deactivation never reached the backend.
    assert_eq!(backend.calls.lock().len(), 1);
    assert_eq!(backend.urls.lock().len(), 1);

    // Re-enable mints a fresh generation; the old Arc remains invalid while the new one works.
    mgr.set_enabled(id, true).unwrap();
    assert!(mgr.is_enabled(id));
    let second_gen = slot
        .lock()
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .cloned()
        .expect("launcher granted after re-enable");
    assert!(!Arc::ptr_eq(&first_gen, &second_gen));

    assert!(matches!(
        first_gen.open_shell_target("ms-settings:display", None, true),
        Err(NianovaError::PermissionDenied(_))
    ));
    assert!(first_gen.list_browsers().is_empty());
    assert!(!first_gen.system_tool_exists("gpedit.msc"));

    second_gen
        .open_shell_target(
            "rundll32.exe",
            Some("sysdm.cpl,EditEnvironmentVariables"),
            true,
        )
        .unwrap();
    assert_eq!(backend.calls.lock().len(), 2);
    assert_eq!(
        backend.calls.lock().last().unwrap(),
        &(
            "rundll32.exe".to_owned(),
            Some("sysdm.cpl,EditEnvironmentVariables".to_owned()),
            true
        )
    );
}
