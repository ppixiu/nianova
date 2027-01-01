//! Phase C2b `IndexScopePreset` search scope and bound roots tests.

use std::collections::BTreeSet;
use std::path::PathBuf;

use nianova_core::{AppSettings, IndexScopePreset};
use nianova_platform::DefaultSearchLocations;

use crate::runtime::{effective_bound_roots_for_mode, resolve_search_scope_for_mode};

fn synthetic_locations() -> DefaultSearchLocations {
    DefaultSearchLocations {
        // Disjoint from drive roots and profile so expected sets have no parent-child pruning.
        user_roots: vec![PathBuf::from(r"H:\UserA"), PathBuf::from(r"H:\UserB")],
        user_profile: Some(PathBuf::from(r"C:\Users\tester")),
        fixed_ntfs_drives: vec![PathBuf::from(r"C:\"), PathBuf::from(r"D:\")],
        fixed_data_drives: vec![PathBuf::from(r"D:\"), PathBuf::from(r"E:\")],
        ..Default::default()
    }
}

fn path_set(paths: impl IntoIterator<Item = PathBuf>) -> BTreeSet<String> {
    paths
        .into_iter()
        .map(|p| p.to_string_lossy().replace('/', "\\").to_ascii_lowercase())
        .collect()
}

fn assert_scope_consistent(
    settings: &AppSettings,
    locations: &DefaultSearchLocations,
    service_connected: bool,
    expected: Vec<PathBuf>,
) {
    let scope = resolve_search_scope_for_mode(settings, locations, service_connected);
    let expected_set = path_set(expected);
    assert_eq!(
        path_set(scope.file_roots.iter().cloned()),
        expected_set,
        "resolve_search_scope_for_mode preset={:?} connected={service_connected}",
        settings.index_scope_preset
    );

    let mut settings_clone = settings.clone();
    let bound =
        effective_bound_roots_for_mode(&mut settings_clone, locations, &[], service_connected);
    assert_eq!(
        path_set(bound.into_iter().map(|b| b.configured_path)),
        expected_set,
        "effective_bound_roots_for_mode preset={:?} connected={service_connected}",
        settings.index_scope_preset
    );
}

#[test]
fn smart_all_local_scope_depends_on_service_connection() {
    let locations = synthetic_locations();
    let mut settings = AppSettings {
        index_scope_preset: IndexScopePreset::SmartAllLocal,
        index_roots: vec![r"F:\CustomRoot".to_string()],
        ..AppSettings::default()
    };

    // Service connected: fixed NTFS drives + user roots + manual index_roots.
    assert_scope_consistent(
        &settings,
        &locations,
        true,
        vec![
            PathBuf::from(r"C:\"),
            PathBuf::from(r"D:\"),
            PathBuf::from(r"H:\UserA"),
            PathBuf::from(r"H:\UserB"),
            PathBuf::from(r"F:\CustomRoot"),
        ],
    );

    // Service disconnected: user_profile + fixed_data_drives + user_roots + index_roots, never C:\ root.
    assert_scope_consistent(
        &settings,
        &locations,
        false,
        vec![
            PathBuf::from(r"C:\Users\tester"),
            PathBuf::from(r"D:\"),
            PathBuf::from(r"E:\"),
            PathBuf::from(r"H:\UserA"),
            PathBuf::from(r"H:\UserB"),
            PathBuf::from(r"F:\CustomRoot"),
        ],
    );
    let disconnected = resolve_search_scope_for_mode(&settings, &locations, false);
    assert!(
        !disconnected.file_roots.contains(&PathBuf::from(r"C:\")),
        "fallback SmartAllLocal must not scan C:\\ root"
    );

    settings.index_roots.clear();
    assert_scope_consistent(
        &settings,
        &locations,
        true,
        vec![
            PathBuf::from(r"C:\"),
            PathBuf::from(r"D:\"),
            PathBuf::from(r"H:\UserA"),
            PathBuf::from(r"H:\UserB"),
        ],
    );
}

#[test]
fn user_only_scope_ignores_drive_roots_and_profile() {
    let locations = synthetic_locations();
    let settings = AppSettings {
        index_scope_preset: IndexScopePreset::UserOnly,
        index_roots: vec![r"F:\CustomRoot".to_string()],
        ..AppSettings::default()
    };
    for connected in [true, false] {
        assert_scope_consistent(
            &settings,
            &locations,
            connected,
            vec![
                PathBuf::from(r"H:\UserA"),
                PathBuf::from(r"H:\UserB"),
                PathBuf::from(r"F:\CustomRoot"),
            ],
        );
    }
}

#[test]
fn custom_only_scope_uses_only_index_roots_and_empty_is_empty() {
    let locations = synthetic_locations();
    for connected in [true, false] {
        let settings_with = AppSettings {
            index_scope_preset: IndexScopePreset::CustomOnly,
            index_roots: vec![r"F:\CustomRoot".to_string()],
            ..AppSettings::default()
        };
        assert_scope_consistent(
            &settings_with,
            &locations,
            connected,
            vec![PathBuf::from(r"F:\CustomRoot")],
        );

        let settings_empty = AppSettings {
            index_scope_preset: IndexScopePreset::CustomOnly,
            index_roots: Vec::new(),
            ..AppSettings::default()
        };
        assert_scope_consistent(&settings_empty, &locations, connected, Vec::new());
        let scope = resolve_search_scope_for_mode(&settings_empty, &locations, connected);
        assert!(scope.file_roots.is_empty());
        let mut s2 = settings_empty.clone();
        assert!(effective_bound_roots_for_mode(&mut s2, &locations, &[], connected).is_empty());
    }
}
