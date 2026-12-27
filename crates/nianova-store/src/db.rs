//! SQLite connection handle, idempotent schema migrations, and repositories.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use nianova_ext_sdk::{NianovaError, Result, validate_namespaced_id};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const SCHEMA_V1_SQL: &str = "
CREATE TABLE IF NOT EXISTS app_settings (
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ext_settings (
    ext_id TEXT NOT NULL,
    key TEXT NOT NULL,
    value_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (ext_id, key)
);
CREATE TABLE IF NOT EXISTS mru_entries (
    path TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    kind TEXT NOT NULL,
    open_count INTEGER NOT NULL,
    last_opened_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS exclusion_rules (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    pattern TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    source_pack TEXT,
    created_at INTEGER NOT NULL
);
";

/// Persisted most-recently-used entry record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MruEntry {
    pub path: String,
    pub title: String,
    pub kind: String,
    pub open_count: u64,
    pub last_opened_at: i64,
    #[serde(default)]
    pub volume_key: Option<String>,
    #[serde(default)]
    pub key_path: String,
}

/// Persisted exclusion rule row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionRuleRecord {
    pub id: String,
    pub kind: String,
    pub pattern: String,
    pub enabled: bool,
    pub source_pack: Option<String>,
    pub created_at: i64,
}

/// Thread-safe SQLite handle configured with WAL, busy timeout, and foreign keys.
#[derive(Clone)]
pub struct DbHandle {
    conn: Arc<Mutex<Connection>>,
}

impl DbHandle {
    /// Opens or creates the SQLite database at `db_path` and runs pending migrations.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path).map_err(db_err)?;
        Self::init(conn)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             PRAGMA cache_size = -1024;
             PRAGMA temp_store = FILE;",
        )
        .map_err(db_err)?;
        apply_migrations(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Returns the highest applied schema migration version (`0` if none).
    pub fn schema_version(&self) -> Result<i64> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)
    }

    pub fn get_app_setting(&self, key: &str) -> Result<Option<Value>> {
        validate_non_empty(key, "setting key")?;
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        parse_optional_json(raw, "app_settings", key)
    }

    pub fn set_app_setting(&self, key: &str, value: &Value) -> Result<()> {
        validate_non_empty(key, "setting key")?;
        let value_json = serialize_json(value, "app_settings", key)?;
        let now = now_millis();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO app_settings (key, value_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at",
            params![key, value_json, now],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn delete_app_setting(&self, key: &str) -> Result<()> {
        validate_non_empty(key, "setting key")?;
        let conn = self.conn.lock();
        conn.execute("DELETE FROM app_settings WHERE key = ?1", params![key])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn get_ext_setting(&self, ext_id: &str, key: &str) -> Result<Option<Value>> {
        validate_namespaced_id(ext_id)?;
        validate_non_empty(key, "extension setting key")?;
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM ext_settings WHERE ext_id = ?1 AND key = ?2",
                params![ext_id, key],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        parse_optional_json(raw, ext_id, key)
    }

    pub fn set_ext_setting(&self, ext_id: &str, key: &str, value: &Value) -> Result<()> {
        validate_namespaced_id(ext_id)?;
        validate_non_empty(key, "extension setting key")?;
        let value_json = serialize_json(value, ext_id, key)?;
        let now = now_millis();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO ext_settings (ext_id, key, value_json, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(ext_id, key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at",
            params![ext_id, key, value_json, now],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn delete_ext_setting(&self, ext_id: &str, key: &str) -> Result<()> {
        validate_namespaced_id(ext_id)?;
        validate_non_empty(key, "extension setting key")?;
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM ext_settings WHERE ext_id = ?1 AND key = ?2",
            params![ext_id, key],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn record_mru_open(&self, path: &str, title: &str, kind: &str) -> Result<()> {
        self.record_mru_with_volume(path, title, kind, None, path)
    }

    pub fn record_mru_with_volume(
        &self,
        path: &str,
        title: &str,
        kind: &str,
        volume_key: Option<&str>,
        key_path: &str,
    ) -> Result<()> {
        if path.is_empty() || key_path.is_empty() {
            return Err(NianovaError::InvalidInput(
                "mru path cannot be empty".into(),
            ));
        }
        let now = now_millis();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO mru_entries (path, title, kind, open_count, last_opened_at, volume_key, key_path)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)
             ON CONFLICT(volume_key, key_path) DO UPDATE SET
                 path = excluded.path,
                 title = excluded.title,
                 kind = excluded.kind,
                 open_count = MIN(mru_entries.open_count, 9223372036854775806) + 1,
                 last_opened_at = excluded.last_opened_at",
            params![path, title, kind, now, volume_key.unwrap_or_default(), key_path],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn list_mru(&self, limit: usize) -> Result<Vec<MruEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT path, title, kind, open_count, last_opened_at, volume_key, key_path
                 FROM mru_entries
                 ORDER BY last_opened_at DESC, open_count DESC, path ASC
                 LIMIT ?1",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![limit_i64], |row| {
                let count: i64 = row.get(3)?;
                let volume: String = row.get(5)?;
                Ok(MruEntry {
                    path: row.get(0)?,
                    title: row.get(1)?,
                    kind: row.get(2)?,
                    open_count: u64::try_from(count).unwrap_or(0),
                    last_opened_at: row.get(4)?,
                    volume_key: (!volume.is_empty()).then_some(volume),
                    key_path: row.get(6)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)
    }

    /// Gives recently used and frequently used entries each a bounded share of the candidates.
    pub fn list_usage_candidates(&self, limit: usize) -> Result<Vec<MruEntry>> {
        let limit = limit.min(5000);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock();
        let load = |order: &str| -> Result<Vec<MruEntry>> {
            let query = format!(
                "SELECT path, title, kind, open_count, last_opened_at, volume_key, key_path FROM mru_entries ORDER BY {order} LIMIT ?1"
            );
            let mut stmt = conn.prepare(&query).map_err(db_err)?;
            let rows = stmt
                .query_map(params![limit as i64], |row| {
                    let count: i64 = row.get(3)?;
                    let volume: String = row.get(5)?;
                    Ok(MruEntry {
                        path: row.get(0)?,
                        title: row.get(1)?,
                        kind: row.get(2)?,
                        open_count: u64::try_from(count).unwrap_or(0),
                        last_opened_at: row.get(4)?,
                        volume_key: (!volume.is_empty()).then_some(volume),
                        key_path: row.get(6)?,
                    })
                })
                .map_err(db_err)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)
        };
        let recent = load("last_opened_at DESC, open_count DESC, path ASC, volume_key ASC")?;
        let frequent = load("open_count DESC, last_opened_at DESC, path ASC, volume_key ASC")?;
        let mut result = Vec::with_capacity(limit);
        let mut seen = std::collections::HashSet::new();
        let mut recent = recent.into_iter();
        let mut frequent = frequent.into_iter();
        while result.len() < limit {
            let mut had_candidate = false;
            for source in [&mut recent, &mut frequent] {
                for row in source.by_ref() {
                    had_candidate = true;
                    if seen.insert((row.volume_key.clone(), row.key_path.clone())) {
                        result.push(row);
                        break;
                    }
                }
                if result.len() == limit {
                    break;
                }
            }
            if !had_candidate {
                break;
            }
        }
        Ok(result)
    }

    pub fn list_exclusion_rules(&self) -> Result<Vec<ExclusionRuleRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, pattern, enabled, source_pack, created_at
                 FROM exclusion_rules
                 ORDER BY created_at ASC, id ASC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                let enabled_int: i64 = row.get(3)?;
                Ok(ExclusionRuleRecord {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    pattern: row.get(2)?,
                    enabled: enabled_int != 0,
                    source_pack: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)
    }

    /// Replaces the entire exclusion rule set atomically inside a transaction.
    pub fn replace_exclusion_rules(&self, rules: &[ExclusionRuleRecord]) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute("DELETE FROM exclusion_rules", [])
            .map_err(db_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO exclusion_rules (id, kind, pattern, enabled, source_pack, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )
                .map_err(db_err)?;
            for rule in rules {
                if rule.id.is_empty() {
                    return Err(NianovaError::InvalidInput(
                        "exclusion rule id cannot be empty".into(),
                    ));
                }
                stmt.execute(params![
                    rule.id,
                    rule.kind,
                    rule.pattern,
                    i64::from(rule.enabled),
                    rule.source_pack,
                    rule.created_at,
                ])
                .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }
}

fn apply_migrations(conn: &mut Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             applied_at INTEGER NOT NULL
         );",
    )
    .map_err(db_err)?;

    let current_version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)?;

    if current_version < 1 {
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute_batch(SCHEMA_V1_SQL).map_err(db_err)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
            params![now_millis()],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        tracing::info!(version = 1, "applied sqlite schema migration");
    }

    if current_version < 2 {
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute_batch("ALTER TABLE mru_entries RENAME TO mru_entries_v1;
            CREATE TABLE mru_entries (
                path TEXT NOT NULL, title TEXT NOT NULL, kind TEXT NOT NULL,
                open_count INTEGER NOT NULL, last_opened_at INTEGER NOT NULL,
                volume_key TEXT NOT NULL DEFAULT '', key_path TEXT NOT NULL,
                PRIMARY KEY (volume_key, key_path)
            );
            INSERT INTO mru_entries (path, title, kind, open_count, last_opened_at, volume_key, key_path)
                SELECT path, title, kind, open_count, last_opened_at, '', path FROM mru_entries_v1;
            DROP TABLE mru_entries_v1;").map_err(db_err)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (2, ?1)",
            params![now_millis()],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
    }

    Ok(())
}

fn validate_non_empty(key: &str, label: &str) -> Result<()> {
    if key.is_empty() {
        return Err(NianovaError::InvalidKey(format!("{label} cannot be empty")));
    }
    Ok(())
}

fn serialize_json(value: &Value, scope: &str, key: &str) -> Result<String> {
    serde_json::to_string(value).map_err(|err| {
        NianovaError::Storage(format!("failed to serialize setting {scope}/{key}: {err}"))
    })
}

fn parse_optional_json(raw: Option<String>, scope: &str, key: &str) -> Result<Option<Value>> {
    raw.map(|text| {
        serde_json::from_str(&text).map_err(|err| {
            NianovaError::Storage(format!(
                "failed to parse stored JSON for {scope}/{key}: {err}"
            ))
        })
    })
    .transpose()
}

fn now_millis() -> i64 {
    Utc::now().timestamp_millis()
}

fn db_err(err: rusqlite::Error) -> NianovaError {
    NianovaError::Storage(format!("sqlite error: {err}"))
}

#[cfg(test)]
mod phase_m3_pragma_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn db_open_sets_bounded_cache_size_and_file_temp_store() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("phase_m3_pragmas.sqlite3");
        let handle = DbHandle::open(&db_path).unwrap();
        {
            let conn = handle.conn.lock();
            let cache_size: i64 = conn
                .query_row("PRAGMA cache_size", [], |row| row.get(0))
                .unwrap();
            let temp_store: i64 = conn
                .query_row("PRAGMA temp_store", [], |row| row.get(0))
                .unwrap();
            assert_eq!(cache_size, -1024, "cache_size must be -1024 (1 MiB)");
            assert_eq!(temp_store, 1, "temp_store must be FILE (1)");
        }
        drop(handle);

        let reopened = DbHandle::open(&db_path).unwrap();
        let conn = reopened.conn.lock();
        let cache_size: i64 = conn
            .query_row("PRAGMA cache_size", [], |row| row.get(0))
            .unwrap();
        let temp_store: i64 = conn
            .query_row("PRAGMA temp_store", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cache_size, -1024);
        assert_eq!(temp_store, 1);
    }
}
