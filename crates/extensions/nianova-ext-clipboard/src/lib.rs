//! Official clipboard history extension (`official.clipboard`).

pub mod model;
pub mod store;
#[cfg(feature = "ui-gpui")]
pub mod ui;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use chrono::Utc;
use nianova_ext_sdk::{
    ActionGroup, ClipboardPayload, ClipboardReadResult, ClipboardSubscription, CommandContribution,
    CommandHandler, ContextActionContribution, EXT_API_VERSION, ExtensionHost, ExtensionKind,
    ExtensionManifest, ExtensionStorage, FilePredicate, HostClipboard, HostNotifier,
    HotkeyContribution, HotkeySpec, NianovaError, NianovaExtension, Permission, Result,
    TrayEntryContribution,
};
use parking_lot::{Mutex, RwLock};

pub use model::{
    ACTION_CLIPBOARD_COPY_FILE, CMD_CLIPBOARD_COPY_FILE, CMD_CLIPBOARD_TOGGLE, ClipboardFilter,
    ClipboardRecord, ClipboardRecordKind, ClipboardSettings, DEFAULT_MAX_IMAGE_MB,
    DEFAULT_MAX_ITEMS, DEFAULT_MAX_STORAGE_MB, DEFAULT_MAX_TEXT_KB, EXT_CLIPBOARD_ID,
    HOTKEY_CLIPBOARD_TOGGLE, MAX_IMAGE_MB_PRESETS, MAX_ITEMS_PRESETS, MAX_MAX_IMAGE_MB,
    MAX_MAX_ITEMS, MAX_MAX_STORAGE_MB, MAX_MAX_TEXT_KB, MAX_STORAGE_MB_PRESETS, MIN_MAX_IMAGE_MB,
    MIN_MAX_ITEMS, MIN_MAX_STORAGE_MB, MIN_MAX_TEXT_KB, compute_payload_hash, filter_records,
    format_bytes, format_short_time, make_thumbnail_png, select_eviction_ids, single_line_preview,
    truncate_utf8_bytes,
};

pub const TRAY_CLIPBOARD_ENTRY: &str = "official.clipboard.tray";

const SOURCE_LABEL: &str = "剪切板";
const DEFAULT_TOGGLE_HOTKEY: &str = "Alt+V";

struct ClipboardState {
    records: Vec<ClipboardRecord>,
    settings: ClipboardSettings,
    version: u64,
    last_self_write: Option<(u32, String, Instant)>,
    reader: Option<Arc<dyn HostClipboard>>,
    writer: Option<Arc<dyn HostClipboard>>,
    storage: Option<Arc<dyn ExtensionStorage>>,
    notifier: Option<Arc<dyn HostNotifier>>,
    active_flag: Arc<AtomicBool>,
}

impl Default for ClipboardState {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            settings: ClipboardSettings::default(),
            version: 0,
            last_self_write: None,
            reader: None,
            writer: None,
            storage: None,
            notifier: None,
            active_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct RuntimeHandles {
    settings: ClipboardSettings,
    records: Vec<ClipboardRecord>,
    reader: Arc<dyn HostClipboard>,
    writer: Arc<dyn HostClipboard>,
    storage: Arc<dyn ExtensionStorage>,
    notifier: Arc<dyn HostNotifier>,
    active_flag: Arc<AtomicBool>,
}

struct ReadWorkerState {
    running: AtomicBool,
    pending: AtomicBool,
}

impl Default for ReadWorkerState {
    fn default() -> Self {
        Self {
            running: AtomicBool::new(false),
            pending: AtomicBool::new(false),
        }
    }
}

/// Thread-safe runtime service backing both the extension lifecycle and optional GPUI views.
pub struct ClipboardService {
    mutation_lock: Mutex<()>,
    state: RwLock<ClipboardState>,
    subscription: Mutex<Option<ClipboardSubscription>>,
    id_seq: AtomicU64,
    ui_close_gen: AtomicU64,
    #[cfg(feature = "ui-gpui")]
    settings_applied: AtomicBool,
}

impl Default for ClipboardService {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardService {
    pub fn new() -> Self {
        Self {
            mutation_lock: Mutex::new(()),
            state: RwLock::new(ClipboardState::default()),
            subscription: Mutex::new(None),
            id_seq: AtomicU64::new(1),
            ui_close_gen: AtomicU64::new(0),
            #[cfg(feature = "ui-gpui")]
            settings_applied: AtomicBool::new(false),
        }
    }

    fn next_record_id(&self, hash_prefix: &str, now_ms: i64) -> String {
        let seq = self.id_seq.fetch_add(1, Ordering::Relaxed);
        format!("{hash_prefix}-{now_ms}-{seq}")
    }

    fn is_self_write(
        last: &Option<(u32, String, Instant)>,
        sequence: u32,
        hash: &str,
        now: Instant,
    ) -> bool {
        let Some((last_seq, last_hash, written_at)) = last else {
            return false;
        };
        if sequence != 0 && *last_seq != 0 && sequence == *last_seq {
            return true;
        }
        now.saturating_duration_since(*written_at) < model::SELF_WRITE_WINDOW && hash == last_hash
    }

    fn attach_runtime(&self, runtime: RuntimeHandles) {
        {
            let mut st = self.state.write();
            st.settings = runtime.settings;
            st.records = runtime.records;
            st.reader = Some(runtime.reader);
            st.writer = Some(runtime.writer);
            st.storage = Some(runtime.storage);
            st.notifier = Some(runtime.notifier);
            st.last_self_write = None;
            st.active_flag = runtime.active_flag;
            st.version = st.version.wrapping_add(1);
        }
        *self.subscription.lock() = None;
    }

    fn set_subscription(&self, sub: ClipboardSubscription) {
        *self.subscription.lock() = Some(sub);
    }

    fn detach_runtime(&self) {
        {
            let mut st = self.state.write();
            st.active_flag.store(false, Ordering::Release);
            st.reader = None;
            st.writer = None;
            st.storage = None;
            st.notifier = None;
            st.last_self_write = None;
        }
        let old_sub = self.subscription.lock().take();
        drop(old_sub);
        self.ui_close_gen.fetch_add(1, Ordering::Release);
    }

    /// Monotonically increasing generation bumped whenever the clipboard popup should close.
    pub fn ui_close_generation(&self) -> u64 {
        self.ui_close_gen.load(Ordering::Acquire)
    }

    /// Returns whether this extension's current runtime generation is active.
    pub fn is_active(&self) -> bool {
        self.state.read().active_flag.load(Ordering::Acquire)
    }

    /// Monotonically increasing revision bumped on every state change for lightweight UI refresh.
    pub fn version(&self) -> u64 {
        self.state.read().version
    }

    /// Returns a cloned copy of the active clipboard settings.
    pub fn settings(&self) -> ClipboardSettings {
        self.state.read().settings.clone()
    }

    /// Returns `(total_items, pinned_items, total_approx_bytes)`.
    pub fn stats(&self) -> (usize, usize, u64) {
        let st = self.state.read();
        let total = st.records.len();
        let pinned = st.records.iter().filter(|r| r.pinned).count();
        let bytes = st.records.iter().map(|r| r.approx_bytes).sum();
        (total, pinned, bytes)
    }

    /// Returns a filtered, recency-sorted snapshot of clipboard history.
    pub fn snapshot_records(&self, filter: ClipboardFilter, query: &str) -> Vec<ClipboardRecord> {
        let st = self.state.read();
        filter_records(&st.records, filter, query)
    }

    /// Loads a preview PNG thumbnail (with original-image fallback) from extension storage.
    pub fn read_preview_image(&self, record: &ClipboardRecord) -> Option<Vec<u8>> {
        let storage = self.state.read().storage.clone()?;
        store::read_preview_image(storage.as_ref(), record)
    }

    /// Schedules a coalesced off-callback clipboard read so Win32 listeners never block.
    fn schedule_background_read(
        self: &Arc<Self>,
        active_flag: Arc<AtomicBool>,
        worker: &Arc<ReadWorkerState>,
    ) {
        if !active_flag.load(Ordering::Acquire) {
            return;
        }
        worker.pending.store(true, Ordering::Release);
        if worker
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let svc = Arc::clone(self);
        let worker_thread = Arc::clone(worker);
        let spawned = std::thread::Builder::new()
            .name("nianova-clipboard-read".into())
            .spawn(move || {
                let worker = worker_thread;
                loop {
                    worker.pending.store(false, Ordering::Release);
                    if active_flag.load(Ordering::Acquire) {
                        let reader = svc.state.read().reader.clone();
                        if let Some(reader) = reader {
                            match reader.read_current() {
                                Ok(outcome) => {
                                    let now_ms = Utc::now().timestamp_millis();
                                    if let Err(err) =
                                        svc.ingest_for_generation(outcome, now_ms, &active_flag)
                                    {
                                        tracing::warn!(
                                            error = %err,
                                            "failed to ingest clipboard update"
                                        );
                                    }
                                }
                                Err(err) => {
                                    tracing::debug!(
                                        error = %err,
                                        "clipboard read skipped due to error"
                                    );
                                }
                            }
                        }
                    }
                    if !worker.pending.load(Ordering::Acquire) {
                        worker.running.store(false, Ordering::Release);
                        if worker.pending.load(Ordering::Acquire)
                            && worker
                                .running
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                        {
                            continue;
                        }
                        break;
                    }
                }
            });
        if let Err(err) = spawned {
            worker.running.store(false, Ordering::Release);
            tracing::warn!(error = %err, "failed to spawn clipboard reader thread");
        }
    }

    fn prune_records(
        records: &mut Vec<ClipboardRecord>,
        settings: &ClipboardSettings,
    ) -> Vec<ClipboardRecord> {
        let evict_ids = select_eviction_ids(records, settings);
        if evict_ids.is_empty() {
            return Vec::new();
        }
        let ids: std::collections::HashSet<_> = evict_ids.into_iter().collect();
        records
            .extract_if(.., |rec| ids.contains(&rec.id))
            .collect()
    }

    /// Commit the replacement index before unlinking any image it used to reference.
    fn persist_records(
        storage: &dyn ExtensionStorage,
        records: &[ClipboardRecord],
        evicted: &[ClipboardRecord],
    ) -> Result<()> {
        store::save_index(storage, records)?;
        for rec in evicted {
            store::delete_record_blobs(storage, rec, records);
        }
        Ok(())
    }

    fn normalize_payload(
        payload: ClipboardPayload,
        settings: &ClipboardSettings,
    ) -> Option<ClipboardPayload> {
        match payload {
            ClipboardPayload::Text(text) => {
                if text.trim().is_empty() {
                    return None;
                }
                Some(ClipboardPayload::Text(text))
            }
            ClipboardPayload::ImagePng {
                png_bytes,
                width,
                height,
            } => {
                if png_bytes.is_empty() {
                    return None;
                }
                if png_bytes.len() as u64 > settings.max_image_bytes() {
                    tracing::warn!(
                        bytes = png_bytes.len(),
                        limit = settings.max_image_bytes(),
                        "skipped oversized clipboard image"
                    );
                    return None;
                }
                let (w, h) = if width == 0 || height == 0 {
                    model::png_dimensions(&png_bytes).unwrap_or((width, height))
                } else {
                    (width, height)
                };
                Some(ClipboardPayload::ImagePng {
                    png_bytes,
                    width: w,
                    height: h,
                })
            }
            ClipboardPayload::Files(mut paths) => {
                paths.retain(|p| !p.trim().is_empty());
                if paths.is_empty() {
                    return None;
                }
                Some(ClipboardPayload::Files(paths))
            }
        }
    }

    /// Persists an already-normalized payload into history; caller must hold `mutation_lock`.
    fn ingest_payload_unlocked(
        &self,
        storage: &dyn ExtensionStorage,
        settings: &ClipboardSettings,
        normalized_payload: ClipboardPayload,
        hash: String,
        now_ms: i64,
    ) -> Result<bool> {
        let mut records = self.state.read().records.clone();
        if let Some(existing) = records.iter_mut().find(|r| r.hash == hash) {
            if !settings.dedup_update_time {
                return Ok(false);
            }
            existing.updated_at = now_ms;
            store::save_index(storage, &records)?;
            let mut st = self.state.write();
            if !st.active_flag.load(Ordering::Acquire) {
                return Ok(false);
            }
            st.records = records;
            st.version = st.version.wrapping_add(1);
            return Ok(true);
        }

        let hash_prefix = &hash[..16];
        let (kind, approx_bytes) = match normalized_payload {
            ClipboardPayload::Text(raw) => {
                let (text, truncated) = truncate_utf8_bytes(&raw, settings.max_text_bytes());
                let char_count = text.chars().count();
                let bytes = text.len() as u64;
                (
                    ClipboardRecordKind::Text {
                        text,
                        char_count,
                        truncated,
                    },
                    bytes,
                )
            }
            ClipboardPayload::ImagePng {
                png_bytes,
                width,
                height,
            } => {
                let byte_size = png_bytes.len() as u64;
                let (image_blob, thumb_blob) =
                    store::put_image_blobs(storage, hash_prefix, &png_bytes)?;
                (
                    ClipboardRecordKind::Image {
                        width,
                        height,
                        byte_size,
                        image_blob,
                        thumb_blob,
                    },
                    byte_size,
                )
            }
            ClipboardPayload::Files(paths) => {
                let bytes: u64 = paths.iter().map(|p| p.len() as u64).sum();
                (ClipboardRecordKind::Files { paths }, bytes)
            }
        };

        let record = ClipboardRecord {
            id: self.next_record_id(hash_prefix, now_ms),
            hash,
            kind,
            pinned: false,
            created_at: now_ms,
            updated_at: now_ms,
            approx_bytes,
        };
        records.push(record);
        let evicted = Self::prune_records(&mut records, settings);
        Self::persist_records(storage, &records, &evicted)?;

        let mut st = self.state.write();
        if !st.active_flag.load(Ordering::Acquire) {
            return Ok(false);
        }
        st.records = records;
        st.version = st.version.wrapping_add(1);
        Ok(true)
    }

    fn ingest_local_copy(&self, payload: &ClipboardPayload, now_ms: i64) -> Result<bool> {
        let _guard = self.mutation_lock.lock();
        let (storage, settings, active) = {
            let st = self.state.read();
            (
                st.storage.clone(),
                st.settings.clone(),
                st.active_flag.load(Ordering::Acquire),
            )
        };
        if !active {
            return Ok(false);
        }
        let Some(storage) = storage else {
            return Ok(false);
        };
        let Some(normalized) = Self::normalize_payload(payload.clone(), &settings) else {
            return Ok(false);
        };
        let hash = compute_payload_hash(&normalized);
        self.ingest_payload_unlocked(storage.as_ref(), &settings, normalized, hash, now_ms)
    }

    /// Processes a clipboard read outcome according to active state, privacy, dedup, and quotas.
    ///
    /// Returns `Ok(true)` if the history index was modified.
    pub fn ingest_outcome(&self, outcome: ClipboardReadResult, now_ms: i64) -> Result<bool> {
        let generation = Arc::clone(&self.state.read().active_flag);
        self.ingest_for_generation(outcome, now_ms, &generation)
    }

    fn ingest_for_generation(
        &self,
        outcome: ClipboardReadResult,
        now_ms: i64,
        generation: &Arc<AtomicBool>,
    ) -> Result<bool> {
        let _guard = self.mutation_lock.lock();
        if !generation.load(Ordering::Acquire) {
            return Ok(false);
        }
        let (storage, settings, last_self_write, active) = {
            let st = self.state.read();
            (
                st.storage.clone(),
                st.settings.clone(),
                st.last_self_write.clone(),
                st.active_flag.load(Ordering::Acquire),
            )
        };
        if !active {
            return Ok(false);
        }
        let Some(storage) = storage else {
            return Ok(false);
        };

        let (payload, sequence) = match outcome {
            ClipboardReadResult::Empty | ClipboardReadResult::Unsupported => return Ok(false),
            ClipboardReadResult::SensitiveSkipped => {
                tracing::debug!("skipped sensitive clipboard entry");
                return Ok(false);
            }
            ClipboardReadResult::Content { payload, sequence } => (payload, sequence),
        };

        let Some(normalized_payload) = Self::normalize_payload(payload, &settings) else {
            return Ok(false);
        };

        let hash = compute_payload_hash(&normalized_payload);
        let now_inst = Instant::now();
        if Self::is_self_write(&last_self_write, sequence, &hash, now_inst) {
            return Ok(false);
        }

        self.ingest_payload_unlocked(
            storage.as_ref(),
            &settings,
            normalized_payload,
            hash,
            now_ms,
        )
    }

    fn write_with_self_suppression(
        &self,
        writer: &dyn HostClipboard,
        payload: &ClipboardPayload,
    ) -> Result<()> {
        let hash = compute_payload_hash(payload);
        {
            let mut st = self.state.write();
            st.last_self_write = Some((0, hash.clone(), Instant::now()));
        }
        match writer.write_payload(payload) {
            Ok(seq) => {
                let mut st = self.state.write();
                st.last_self_write = Some((seq, hash, Instant::now()));
                Ok(())
            }
            Err(err) => {
                let mut st = self.state.write();
                st.last_self_write = None;
                Err(err)
            }
        }
    }

    /// Writes a single file path as a clipboard file list with self-write suppression
    /// and immediately records it in history so the async echo does not duplicate it.
    pub fn copy_file_path(&self, path: &str) -> Result<()> {
        if path.trim().is_empty() {
            let err = NianovaError::InvalidInput("file path cannot be empty".into());
            tracing::warn!(error = %err, "rejected empty path for copy_file_path");
            return Err(err);
        }
        let (writer, notifier) = {
            let st = self.state.read();
            if !st.active_flag.load(Ordering::Acquire) {
                return Err(NianovaError::PermissionDenied(
                    "clipboard extension is not active".into(),
                ));
            }
            (st.writer.clone(), st.notifier.clone())
        };
        let Some(writer) = writer else {
            let err = NianovaError::Platform("clipboard writer unavailable".into());
            tracing::warn!(path, error = %err, "failed to copy file to clipboard");
            return Err(err);
        };
        let payload = ClipboardPayload::Files(vec![path.to_owned()]);
        if let Err(err) = self.write_with_self_suppression(writer.as_ref(), &payload) {
            tracing::warn!(path, error = %err, "failed to copy file to clipboard");
            return Err(err);
        }
        let now_ms = Utc::now().timestamp_millis();
        if let Err(err) = self.ingest_local_copy(&payload, now_ms) {
            tracing::warn!(
                path,
                error = %err,
                "copied file to clipboard but failed to record history"
            );
        }
        tracing::info!(path, "copied file to clipboard");
        if let Some(notifier) = notifier {
            notifier.notify("已复制文件到剪切板");
        }
        Ok(())
    }

    /// Writes `record_id` back to the clipboard and optionally synthesizes paste into `target_hwnd`.
    pub fn copy_or_paste_record(
        &self,
        record_id: &str,
        paste: bool,
        target_hwnd: Option<isize>,
    ) -> Result<()> {
        let (record, writer, storage, notifier) = {
            let st = self.state.read();
            if !st.active_flag.load(Ordering::Acquire) {
                return Err(NianovaError::PermissionDenied(
                    "clipboard extension is not active".into(),
                ));
            }
            let rec = st
                .records
                .iter()
                .find(|r| r.id == record_id)
                .cloned()
                .ok_or_else(|| NianovaError::NotFound(format!("clipboard item {record_id}")))?;
            (
                rec,
                st.writer.clone(),
                st.storage.clone(),
                st.notifier.clone(),
            )
        };
        let Some(writer) = writer else {
            return Err(NianovaError::Platform(
                "clipboard writer unavailable".into(),
            ));
        };
        let payload = match record.kind {
            ClipboardRecordKind::Text { text, .. } => ClipboardPayload::Text(text),
            ClipboardRecordKind::Files { paths } => ClipboardPayload::Files(paths),
            ClipboardRecordKind::Image {
                width,
                height,
                image_blob,
                ..
            } => {
                let Some(storage) = storage else {
                    return Err(NianovaError::Platform(
                        "clipboard storage unavailable".into(),
                    ));
                };
                let png_bytes = storage
                    .get_blob(&image_blob)?
                    .ok_or_else(|| NianovaError::NotFound("图片文件已丢失或被清理".into()))?;
                ClipboardPayload::ImagePng {
                    png_bytes,
                    width,
                    height,
                }
            }
        };

        self.write_with_self_suppression(writer.as_ref(), &payload)?;
        if !paste {
            if let Some(notifier) = notifier {
                notifier.notify("已复制到剪切板");
            }
            return Ok(());
        }

        match writer.paste_to_target(target_hwnd) {
            Ok(true) => Ok(()),
            Ok(false) => {
                if let Some(notifier) = notifier {
                    notifier.notify("已复制，当前窗口权限受限请手动 Ctrl+V 粘贴");
                }
                Ok(())
            }
            Err(err) => {
                tracing::warn!(error = %err, "paste synthesis failed after clipboard copy");
                if let Some(notifier) = notifier {
                    notifier.notify("已复制，当前窗口权限受限请手动 Ctrl+V 粘贴");
                }
                Ok(())
            }
        }
    }

    /// Toggles the pinned state of `record_id` and returns the new pinned flag.
    pub fn toggle_pin(&self, record_id: &str) -> Result<bool> {
        let _guard = self.mutation_lock.lock();
        let storage = {
            let st = self.state.read();
            if !st.active_flag.load(Ordering::Acquire) {
                return Err(NianovaError::PermissionDenied(
                    "clipboard extension is not active".into(),
                ));
            }
            st.storage.clone()
        };
        let Some(storage) = storage else {
            return Err(NianovaError::Platform(
                "clipboard storage unavailable".into(),
            ));
        };

        let mut records = self.state.read().records.clone();
        let Some(rec) = records.iter_mut().find(|r| r.id == record_id) else {
            return Err(NianovaError::NotFound(format!(
                "clipboard item {record_id}"
            )));
        };
        rec.pinned = !rec.pinned;
        let next_pinned = rec.pinned;
        store::save_index(storage.as_ref(), &records)?;

        let mut st = self.state.write();
        st.records = records;
        st.version = st.version.wrapping_add(1);
        Ok(next_pinned)
    }

    /// Deletes a single clipboard record and cleans up unreferenced image blobs.
    pub fn delete_record(&self, record_id: &str) -> Result<bool> {
        let _guard = self.mutation_lock.lock();
        let storage = {
            let st = self.state.read();
            if !st.active_flag.load(Ordering::Acquire) {
                return Err(NianovaError::PermissionDenied(
                    "clipboard extension is not active".into(),
                ));
            }
            st.storage.clone()
        };
        let Some(storage) = storage else {
            return Err(NianovaError::Platform(
                "clipboard storage unavailable".into(),
            ));
        };

        let mut records = self.state.read().records.clone();
        let Some(pos) = records.iter().position(|r| r.id == record_id) else {
            return Ok(false);
        };
        let removed = records.remove(pos);
        Self::persist_records(storage.as_ref(), &records, &[removed])?;

        let mut st = self.state.write();
        st.records = records;
        st.version = st.version.wrapping_add(1);
        Ok(true)
    }

    /// Removes all unpinned clipboard records while preserving pinned items and deleting evicted blobs.
    pub fn clear_unpinned(&self) -> Result<usize> {
        let _guard = self.mutation_lock.lock();
        let storage = {
            let st = self.state.read();
            if !st.active_flag.load(Ordering::Acquire) {
                return Err(NianovaError::PermissionDenied(
                    "clipboard extension is not active".into(),
                ));
            }
            st.storage.clone()
        };
        let Some(storage) = storage else {
            return Err(NianovaError::Platform(
                "clipboard storage unavailable".into(),
            ));
        };

        let mut records = self.state.read().records.clone();
        let removed: Vec<_> = records.extract_if(.., |rec| !rec.pinned).collect();
        if removed.is_empty() {
            return Ok(0);
        }
        Self::persist_records(storage.as_ref(), &records, &removed)?;

        let count = removed.len();
        let mut st = self.state.write();
        st.records = records;
        st.version = st.version.wrapping_add(1);
        Ok(count)
    }

    /// Reloads settings from `storage` and prunes unpinned records if limits were tightened.
    pub fn reload_settings(&self, storage: &dyn ExtensionStorage) -> Result<usize> {
        let _guard = self.mutation_lock.lock();
        self.apply_settings(storage, store::load_settings(storage)?)
    }

    #[cfg(feature = "ui-gpui")]
    fn update_settings(
        &self,
        storage: &dyn ExtensionStorage,
        edit: impl FnOnce(&mut ClipboardSettings),
    ) -> Result<usize> {
        let _guard = self.mutation_lock.lock();
        let previous = self.settings();
        let mut next = previous.clone();
        edit(&mut next);
        let next = next.sanitized();
        store::save_settings(storage, &next)?;
        let result = self.apply_settings(storage, next);
        if result.is_err()
            && let Err(err) = store::save_settings(storage, &previous)
        {
            tracing::error!(%err, "failed to restore clipboard settings after index write failure");
        }
        result
    }

    // Caller holds mutation_lock for the full persistence transaction.
    fn apply_settings(
        &self,
        storage: &dyn ExtensionStorage,
        next_settings: ClipboardSettings,
    ) -> Result<usize> {
        let mut records = self.state.read().records.clone();
        let evicted = Self::prune_records(&mut records, &next_settings);
        let pruned = evicted.len();
        if pruned > 0 {
            Self::persist_records(storage, &records, &evicted)?;
        }

        let mut st = self.state.write();
        st.settings = next_settings;
        if pruned > 0 {
            st.records = records;
        }
        st.version = st.version.wrapping_add(1);
        Ok(pruned)
    }

    /// Records a manual self-write marker (primarily useful for deterministic unit testing).
    #[cfg(test)]
    pub(crate) fn mark_self_write(&self, sequence: u32, hash: String, when: Instant) {
        self.state.write().last_self_write = Some((sequence, hash, when));
    }
}

struct ToggleFallbackHandler;

impl CommandHandler for ToggleFallbackHandler {
    fn execute(&self, _payload: Option<&str>) -> Result<()> {
        Ok(())
    }
}

struct CopyFileCommandHandler(Arc<ClipboardService>);

impl CommandHandler for CopyFileCommandHandler {
    fn execute(&self, payload: Option<&str>) -> Result<()> {
        let Some(raw_path) = payload.filter(|s| !s.trim().is_empty()) else {
            return Err(NianovaError::InvalidInput(
                "missing file path payload for clipboard copy action".into(),
            ));
        };
        self.0.copy_file_path(raw_path)
    }
}

fn default_toggle_hotkey() -> HotkeyContribution {
    HotkeyContribution {
        id: HOTKEY_CLIPBOARD_TOGGLE.into(),
        command_id: CMD_CLIPBOARD_TOGGLE.into(),
        default_hotkey: HotkeySpec::parse(DEFAULT_TOGGLE_HOTKEY)
            .expect("default clipboard hotkey Alt+V must be valid"),
        description: "打开剪切板面板".into(),
    }
}

/// Official clipboard history extension (`official.clipboard`).
pub struct ClipboardExtension {
    manifest: ExtensionManifest,
    service: Arc<ClipboardService>,
}

impl Default for ClipboardExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardExtension {
    pub fn new() -> Self {
        Self {
            manifest: ExtensionManifest {
                id: EXT_CLIPBOARD_ID.into(),
                display_name: "剪切板".into(),
                version: "1.0.0".into(),
                api_version: EXT_API_VERSION,
                kind: ExtensionKind::OfficialFeature,
                description:
                    "自动记录文本、图片与文件复制历史，支持检索、收藏固定、快速粘贴及隐私内容跳过。"
                        .into(),
                icon_key: Some("clipboard".into()),
                permissions: vec![
                    Permission::ClipboardRead,
                    Permission::ClipboardWrite,
                    Permission::Storage,
                    Permission::GlobalHotkey,
                ],
                can_disable: true,
                default_enabled: true,
            },
            service: Arc::new(ClipboardService::new()),
        }
    }

    /// Returns a shared handle to the underlying [`ClipboardService`] for UI factories.
    pub fn service(&self) -> Arc<ClipboardService> {
        Arc::clone(&self.service)
    }
}

impl NianovaExtension for ClipboardExtension {
    fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    fn declared_hotkeys(&self) -> Vec<HotkeyContribution> {
        vec![default_toggle_hotkey()]
    }

    fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
        let writer = host.clipboard()?;
        let reader = host.clipboard_reader()?;
        let storage = host.storage_handle()?;
        let notifier = host.notifier();

        host.register_command(CommandContribution {
            id: CMD_CLIPBOARD_TOGGLE.into(),
            title: "打开剪切板面板".into(),
            description: "唤起或收起剪切板历史面板".into(),
            handler: Arc::new(ToggleFallbackHandler),
        })?;
        host.register_command(CommandContribution {
            id: CMD_CLIPBOARD_COPY_FILE.into(),
            title: "复制文件到剪切板".into(),
            description: "将选中的文件作为系统文件对象复制到剪切板".into(),
            handler: Arc::new(CopyFileCommandHandler(Arc::clone(&self.service))),
        })?;
        host.register_context_action(ContextActionContribution {
            id: ACTION_CLIPBOARD_COPY_FILE.into(),
            command_id: CMD_CLIPBOARD_COPY_FILE.into(),
            label: "复制文件到剪切板".into(),
            group: ActionGroup::Advanced,
            source_name: SOURCE_LABEL.into(),
            predicate: FilePredicate::FileOnly,
            order: 40,
        })?;
        host.register_hotkey(default_toggle_hotkey())?;
        host.register_tray_entry(TrayEntryContribution {
            id: TRAY_CLIPBOARD_ENTRY.into(),
            command_id: CMD_CLIPBOARD_TOGGLE.into(),
            label: "剪切板".into(),
            hotkey_hint: Some(DEFAULT_TOGGLE_HOTKEY.into()),
            order: 30,
        })?;

        // Registration or loading may fail. Publish the runtime only once both succeed.
        let _guard = self.service.mutation_lock.lock();
        let settings = store::load_settings(storage.as_ref())?;
        let records = store::load_index(storage.as_ref())?;
        let active_flag = Arc::new(AtomicBool::new(true));

        self.service.attach_runtime(RuntimeHandles {
            settings,
            records,
            reader,
            writer,
            storage,
            notifier,
            active_flag: Arc::clone(&active_flag),
        });

        drop(_guard);
        let svc = Arc::clone(&self.service);
        let flag = Arc::clone(&active_flag);
        // A pending read from a retired generation must not consume events from a new one.
        let worker = Arc::new(ReadWorkerState::default());
        match host.subscribe_clipboard(Arc::new(move |_seq| {
            svc.schedule_background_read(Arc::clone(&flag), &worker);
        })) {
            Ok(sub) => {
                self.service.set_subscription(sub);
            }
            Err(err) => {
                tracing::warn!(error = %err, "clipboard monitor unavailable; manual ingest only");
            }
        }
        Ok(())
    }

    fn deactivate(&self, _host: &mut dyn ExtensionHost) {
        self.service.detach_runtime();
    }

    fn on_settings_changed(&self, host: &dyn ExtensionHost) {
        #[cfg(feature = "ui-gpui")]
        if self.service.settings_applied.swap(false, Ordering::AcqRel) {
            // The UI persisted and applied this change on its serial worker.
            return;
        }
        if let Err(err) = self.service.reload_settings(host.storage()) {
            tracing::warn!(error = %err, "failed to reload clipboard settings");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    use nianova_core::{CoreExtension, EventBus, ExtensionManager};
    use nianova_ext_sdk::{
        BlobRef, ContextMenuPolicy, FileCategory, FileEntry, HostCapability, HostClipboardMonitor,
        StorageBucket,
    };
    use nianova_store::{AppDataPaths, AppStorage, RunMode, SqliteAppStorage, StorageScope};
    use tempfile::TempDir;

    use super::*;

    fn tiny_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
        let mut cursor = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        cursor.into_inner()
    }

    fn open_storage(dir: &TempDir) -> Arc<SqliteAppStorage> {
        Arc::new(
            SqliteAppStorage::open(AppDataPaths {
                mode: RunMode::Custom,
                scope: StorageScope::User,
                root: dir.path().to_path_buf(),
            })
            .unwrap(),
        )
    }

    struct MockClipboard {
        writes: Arc<Mutex<Vec<ClipboardPayload>>>,
        next_seq: Arc<AtomicU64>,
        current: Arc<Mutex<ClipboardReadResult>>,
        paste_ok: Arc<AtomicBool>,
    }

    impl MockClipboard {
        fn new() -> Self {
            Self {
                writes: Arc::new(Mutex::new(Vec::new())),
                next_seq: Arc::new(AtomicU64::new(10)),
                current: Arc::new(Mutex::new(ClipboardReadResult::Empty)),
                paste_ok: Arc::new(AtomicBool::new(true)),
            }
        }
    }

    impl HostClipboard for MockClipboard {
        fn write_text(&self, text: &str) -> Result<()> {
            self.writes.lock().push(ClipboardPayload::Text(text.into()));
            Ok(())
        }

        fn write_payload(&self, payload: &ClipboardPayload) -> Result<u32> {
            self.writes.lock().push(payload.clone());
            Ok(self.next_seq.fetch_add(1, Ordering::SeqCst) as u32)
        }

        fn read_current(&self) -> Result<ClipboardReadResult> {
            Ok(self.current.lock().clone())
        }

        fn sequence_number(&self) -> u32 {
            self.next_seq.load(Ordering::SeqCst) as u32
        }

        fn paste_to_target(&self, _target_hwnd: Option<isize>) -> Result<bool> {
            Ok(self.paste_ok.load(Ordering::SeqCst))
        }
    }

    type ChangeCallback = Arc<dyn Fn(u32) + Send + Sync>;

    struct MockMonitor {
        callback: Arc<Mutex<Option<ChangeCallback>>>,
        cancelled: Arc<AtomicU64>,
    }

    impl MockMonitor {
        fn new() -> Self {
            Self {
                callback: Arc::new(Mutex::new(None)),
                cancelled: Arc::new(AtomicU64::new(0)),
            }
        }

        fn emit(&self, seq: u32) {
            if let Some(cb) = self.callback.lock().clone() {
                cb(seq);
            }
        }
    }

    impl HostClipboardMonitor for MockMonitor {
        fn subscribe(
            &self,
            on_change: Arc<dyn Fn(u32) + Send + Sync>,
        ) -> Result<ClipboardSubscription> {
            *self.callback.lock() = Some(on_change);
            let cb_slot = Arc::clone(&self.callback);
            let cancelled = Arc::clone(&self.cancelled);
            Ok(ClipboardSubscription::new(move || {
                *cb_slot.lock() = None;
                cancelled.fetch_add(1, Ordering::SeqCst);
            }))
        }
    }

    struct ContextGateExtension(ExtensionManifest);
    impl NianovaExtension for ContextGateExtension {
        fn manifest(&self) -> &ExtensionManifest {
            &self.0
        }
        fn activate(&self, host: &mut dyn ExtensionHost) -> Result<()> {
            host.claim_capability(HostCapability::AdvancedContextMenu)
        }
        fn deactivate(&self, _host: &mut dyn ExtensionHost) {}
    }

    fn setup_manager(
        storage: Arc<SqliteAppStorage>,
        clip: Arc<MockClipboard>,
        monitor: Option<Arc<MockMonitor>>,
    ) -> (ExtensionManager, Arc<ClipboardService>) {
        let mut mgr = ExtensionManager::with_clipboard(storage, EventBus::new(), clip);
        if let Some(mon) = monitor {
            mgr.set_clipboard_monitor(mon);
        }
        let ext = ClipboardExtension::new();
        let svc = ext.service();
        mgr.register(Box::new(CoreExtension::new())).unwrap();
        mgr.register(Box::new(ContextGateExtension(ExtensionManifest {
            id: "official.context-menu".into(),
            display_name: "右键高级菜单".into(),
            version: "1.0.0".into(),
            api_version: EXT_API_VERSION,
            kind: ExtensionKind::OfficialExtension,
            description: "gate".into(),
            icon_key: None,
            permissions: vec![],
            can_disable: true,
            default_enabled: true,
        })))
        .unwrap();
        mgr.register(Box::new(ext)).unwrap();
        mgr.activate_all(&BTreeSet::new(), &BTreeMap::new());
        (mgr, svc)
    }

    fn sample_file(path: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            id: 1,
            name: "demo.txt".into(),
            path: path.into(),
            parent_dir: "C:\\docs".into(),
            extension: if is_dir { "" } else { "txt" }.into(),
            category: if is_dir {
                FileCategory::Folder
            } else {
                FileCategory::Document
            },
            size_bytes: 16,
            modified_ts: 0,
            is_dir,
            is_hidden: false,
            is_system: false,
        }
    }

    #[test]
    fn text_image_files_ingest_sha256_dedup_and_update_time() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let clip = Arc::new(MockClipboard::new());
        let (_mgr, svc) = setup_manager(storage, clip, None);

        assert!(
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Text("你好 world".into()),
                    sequence: 1,
                },
                1000,
            )
            .unwrap()
        );
        let png = tiny_png(8, 8, [10, 120, 200, 255]);
        assert!(
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::ImagePng {
                        png_bytes: png.clone(),
                        width: 8,
                        height: 8,
                    },
                    sequence: 2,
                },
                2000,
            )
            .unwrap()
        );
        assert!(
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Files(vec![r"C:\b.txt".into(), r"C:\a.txt".into(),]),
                    sequence: 3,
                },
                3000,
            )
            .unwrap()
        );
        assert_eq!(svc.stats().0, 3);

        // Same text and re-ordered file list deduplicate by SHA-256 and update timestamp.
        assert!(
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Text("你好 world".into()),
                    sequence: 4,
                },
                4000,
            )
            .unwrap()
        );
        assert!(
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Files(vec![r"C:\a.txt".into(), r"C:\b.txt".into(),]),
                    sequence: 5,
                },
                5000,
            )
            .unwrap()
        );
        let all = svc.snapshot_records(ClipboardFilter::All, "");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].updated_at, 5000);
        assert!(matches!(all[0].kind, ClipboardRecordKind::Files { .. }));
        assert_eq!(all[1].updated_at, 4000);
        assert!(matches!(all[1].kind, ClipboardRecordKind::Text { .. }));
        assert_eq!(all[0].hash.len(), 64);

        // With dedup_update_time = false, duplicate content leaves timestamp unchanged.
        let mut settings = svc.settings();
        settings.dedup_update_time = false;
        let ext_store = dir_storage_handle(&dir, &svc);
        store::save_settings(ext_store.as_ref(), &settings).unwrap();
        svc.reload_settings(ext_store.as_ref()).unwrap();

        assert!(
            !svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::ImagePng {
                        png_bytes: png,
                        width: 8,
                        height: 8,
                    },
                    sequence: 6,
                },
                9000,
            )
            .unwrap()
        );
        let imgs = svc.snapshot_records(ClipboardFilter::Image, "");
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].updated_at, 2000);
    }

    fn dir_storage_handle(_dir: &TempDir, svc: &ClipboardService) -> Arc<dyn ExtensionStorage> {
        svc.state.read().storage.clone().unwrap()
    }

    #[test]
    fn self_write_suppression_sequence_and_window() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let clip = Arc::new(MockClipboard::new());
        let (_mgr, svc) = setup_manager(storage, clip, None);

        let payload = ClipboardPayload::Text("self copied".into());
        let hash = compute_payload_hash(&payload);
        svc.mark_self_write(77, hash.clone(), Instant::now());

        // Matching sequence suppresses even with different content.
        assert!(
            !svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Text("other".into()),
                    sequence: 77,
                },
                1000,
            )
            .unwrap()
        );

        // Different sequence but matching hash within 2s window suppresses.
        assert!(
            !svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: payload.clone(),
                    sequence: 78,
                },
                1100,
            )
            .unwrap()
        );

        // Outside the 2s window with a new sequence accepts cleanly.
        svc.mark_self_write(77, hash, Instant::now() - Duration::from_secs(3));
        assert!(
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload,
                    sequence: 79,
                },
                5000,
            )
            .unwrap()
        );
        assert_eq!(svc.stats().0, 1);
    }

    #[test]
    fn sensitive_skip_empty_text_truncation_and_oversized_image() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let clip = Arc::new(MockClipboard::new());
        let (_mgr, svc) = setup_manager(storage, clip, None);

        let ext_store = dir_storage_handle(&dir, &svc);
        let settings = ClipboardSettings {
            max_text_kb: 32,
            max_image_mb: 1,
            skip_sensitive: false,
            ..ClipboardSettings::default()
        };
        // The old toggle never overrode the OS privacy marker.
        ext_store
            .set_setting_json(
                model::SETTING_CONFIG_KEY,
                serde_json::to_value(settings).unwrap(),
            )
            .unwrap();
        svc.reload_settings(ext_store.as_ref()).unwrap();
        assert!(svc.settings().skip_sensitive);

        assert!(
            !svc.ingest_outcome(ClipboardReadResult::SensitiveSkipped, 1000)
                .unwrap()
        );
        assert!(
            !svc.ingest_outcome(ClipboardReadResult::Empty, 1000)
                .unwrap()
        );
        assert!(
            !svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Text("   \r\n\t  ".into()),
                    sequence: 1,
                },
                1000,
            )
            .unwrap()
        );

        // Oversized image (> 1 MB) is skipped.
        let oversized = vec![0x89u8; 1024 * 1024 + 128];
        assert!(
            !svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::ImagePng {
                        png_bytes: oversized,
                        width: 100,
                        height: 100,
                    },
                    sequence: 2,
                },
                1500,
            )
            .unwrap()
        );

        // Long UTF-8 Chinese text truncates cleanly on char boundary with truncated = true.
        let long_text = "测试".repeat(6000); // 36000 bytes > 32768 bytes
        assert!(
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Text(long_text),
                    sequence: 3,
                },
                2000,
            )
            .unwrap()
        );
        let items = svc.snapshot_records(ClipboardFilter::Text, "");
        assert_eq!(items.len(), 1);
        match &items[0].kind {
            ClipboardRecordKind::Text {
                text, truncated, ..
            } => {
                assert!(*truncated);
                assert!(text.len() <= 32 * 1024);
                assert!(text.ends_with("测试"));
            }
            _ => panic!("expected text record"),
        }
    }

    #[test]
    fn lru_pruning_and_clear_unpinned_preserve_pinned_and_delete_blobs() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let clip = Arc::new(MockClipboard::new());
        let (_mgr, svc) = setup_manager(storage.clone(), clip, None);

        let ext_store = dir_storage_handle(&dir, &svc);
        let settings = ClipboardSettings {
            max_items: 50,
            max_storage_mb: 20,
            ..ClipboardSettings::default()
        };
        store::save_settings(ext_store.as_ref(), &settings).unwrap();
        svc.reload_settings(ext_store.as_ref()).unwrap();

        // Add 1 pinned image and 55 unpinned text/image items -> oldest unpinned evicted.
        let pinned_png = tiny_png(16, 16, [255, 0, 0, 255]);
        svc.ingest_outcome(
            ClipboardReadResult::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes: pinned_png,
                    width: 16,
                    height: 16,
                },
                sequence: 1,
            },
            100,
        )
        .unwrap();
        let pinned_rec = svc.snapshot_records(ClipboardFilter::Image, "")[0].clone();
        assert!(svc.toggle_pin(&pinned_rec.id).unwrap());

        let old_unpinned_png = tiny_png(16, 16, [0, 255, 0, 255]);
        svc.ingest_outcome(
            ClipboardReadResult::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes: old_unpinned_png,
                    width: 16,
                    height: 16,
                },
                sequence: 2,
            },
            200,
        )
        .unwrap();
        let evicted_img_blob = match &svc.snapshot_records(ClipboardFilter::Image, "")[0].kind {
            ClipboardRecordKind::Image { image_blob, .. } => image_blob.clone(),
            _ => panic!("expected image"),
        };

        for i in 0..52 {
            svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: ClipboardPayload::Text(format!("item-{i}")),
                    sequence: 10 + i,
                },
                300 + i as i64,
            )
            .unwrap();
        }

        // Total capped at max_items (50); pinned image survived, old unpinned image blob deleted.
        let (total, pinned, _) = svc.stats();
        assert_eq!(total, 50);
        assert_eq!(pinned, 1);
        assert!(
            storage
                .for_extension(EXT_CLIPBOARD_ID)
                .unwrap()
                .get_blob(&evicted_img_blob)
                .unwrap()
                .is_none(),
            "evicted image blob should be deleted"
        );

        // clear_unpinned retains only the pinned image and deletes any remaining unpinned image blobs.
        let unpinned_png = tiny_png(16, 16, [0, 0, 255, 255]);
        svc.ingest_outcome(
            ClipboardReadResult::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes: unpinned_png,
                    width: 16,
                    height: 16,
                },
                sequence: 99,
            },
            5000,
        )
        .unwrap();
        let unpinned_blob = svc
            .snapshot_records(ClipboardFilter::Image, "")
            .into_iter()
            .find(|r| !r.pinned)
            .map(|r| match r.kind {
                ClipboardRecordKind::Image { image_blob, .. } => image_blob,
                _ => unreachable!(),
            })
            .unwrap();

        let removed = svc.clear_unpinned().unwrap();
        assert!(removed >= 1);
        assert_eq!(svc.stats().0, 1);
        assert_eq!(svc.stats().1, 1);
        assert!(
            storage
                .for_extension(EXT_CLIPBOARD_ID)
                .unwrap()
                .get_blob(&unpinned_blob)
                .unwrap()
                .is_none(),
            "cleared unpinned image blob should be deleted"
        );
        match &pinned_rec.kind {
            ClipboardRecordKind::Image { image_blob, .. } => {
                assert!(
                    storage
                        .for_extension(EXT_CLIPBOARD_ID)
                        .unwrap()
                        .get_blob(image_blob)
                        .unwrap()
                        .is_some()
                );
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn storage_index_and_blob_refs_round_trip_without_absolute_paths() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let clip = Arc::new(MockClipboard::new());
        let (_mgr, svc) = setup_manager(storage.clone(), clip.clone(), None);

        let png = tiny_png(400, 200, [80, 90, 220, 255]);
        svc.ingest_outcome(
            ClipboardReadResult::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes: png,
                    width: 400,
                    height: 200,
                },
                sequence: 1,
            },
            1000,
        )
        .unwrap();

        // Inspect raw history-index.json bytes: zero absolute path strings.
        let ext_store = storage.for_extension(EXT_CLIPBOARD_ID).unwrap();
        let raw = ext_store
            .get_blob(&BlobRef {
                bucket: StorageBucket::Data,
                namespace: EXT_CLIPBOARD_ID.into(),
                key: model::HISTORY_INDEX_KEY.into(),
            })
            .unwrap()
            .expect("index must exist");
        let raw_text = String::from_utf8(raw).unwrap();
        let root_str = dir.path().to_string_lossy();
        assert!(!raw_text.contains(root_str.as_ref()));
        assert!(!raw_text.contains(":\\"));
        assert!(!raw_text.contains("extensions/"));

        // Clear cache bucket to simulate cache eviction; preview falls back to original image and rebuilds.
        storage.clear_bucket(StorageBucket::Cache).unwrap();
        let rec = svc.snapshot_records(ClipboardFilter::Image, "")[0].clone();
        let preview = svc
            .read_preview_image(&rec)
            .expect("must fall back to original image");
        let decoded = image::load_from_memory(&preview).unwrap();
        assert!(decoded.width() <= model::THUMBNAIL_MAX_PX);

        // Reload in a brand new ExtensionManager against the same SqliteAppStorage.
        let (_mgr2, svc2) = setup_manager(storage, clip, None);
        let reloaded = svc2.snapshot_records(ClipboardFilter::Image, "");
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].hash, rec.hash);
    }

    #[test]
    fn corrupt_index_stops_activation_and_preserves_history_until_repaired() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let ext = storage.for_extension(EXT_CLIPBOARD_ID).unwrap();
        let original = b"[{";
        let key = ext
            .put_blob(
                nianova_ext_sdk::ExtBlobBucket::Data,
                model::HISTORY_INDEX_KEY,
                original,
            )
            .unwrap();
        let monitor = Arc::new(MockMonitor::new());
        let (mut manager, service) = setup_manager(
            storage,
            Arc::new(MockClipboard::new()),
            Some(monitor.clone()),
        );
        assert!(!manager.is_active(EXT_CLIPBOARD_ID));
        assert!(!service.is_active());
        assert!(monitor.callback.lock().is_none());
        assert!(
            !service
                .ingest_outcome(
                    ClipboardReadResult::Content {
                        sequence: 1,
                        payload: ClipboardPayload::Text("new".into())
                    },
                    42
                )
                .unwrap()
        );
        assert_eq!(
            ext.get_blob(&key).unwrap().as_deref(),
            Some(original.as_slice())
        );
        ext.delete_blob(&key).unwrap();
        manager.set_enabled(EXT_CLIPBOARD_ID, true).unwrap();
        assert!(service.is_active());
        assert!(monitor.callback.lock().is_some());
    }

    #[test]
    fn invalid_settings_retain_live_preferences_and_block_reactivation() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let ext = storage.for_extension(EXT_CLIPBOARD_ID).unwrap();
        let saved = ClipboardSettings {
            paste_after_select: false,
            ..Default::default()
        };
        store::save_settings(ext.as_ref(), &saved).unwrap();
        let (mut manager, service) = setup_manager(storage, Arc::new(MockClipboard::new()), None);
        ext.set_setting_json(
            model::SETTING_CONFIG_KEY,
            serde_json::json!({"max_items":"bad"}),
        )
        .unwrap();
        assert!(service.reload_settings(ext.as_ref()).is_err());
        assert_eq!(service.settings(), saved);
        manager.set_enabled(EXT_CLIPBOARD_ID, false).unwrap();
        assert!(matches!(
            manager.set_enabled(EXT_CLIPBOARD_ID, true),
            Err(NianovaError::Storage(_))
        ));
        assert!(!service.is_active());
    }

    #[test]
    fn hotkey_conflict_does_not_publish_a_clipboard_runtime() {
        let dir = TempDir::new().unwrap();
        let mut manager = ExtensionManager::with_clipboard(
            open_storage(&dir),
            EventBus::new(),
            Arc::new(MockClipboard::new()),
        );
        let ext = ClipboardExtension::new();
        let service = ext.service();
        manager.register(Box::new(CoreExtension::new())).unwrap();
        manager.register(Box::new(ext)).unwrap();
        let core_override = BTreeMap::from([(
            nianova_core::CMD_SEARCH_TOGGLE.into(),
            HotkeySpec::parse(DEFAULT_TOGGLE_HOTKEY).unwrap(),
        )]);
        manager.activate_all(&BTreeSet::new(), &core_override);
        assert!(!manager.is_active(EXT_CLIPBOARD_ID));
        assert!(matches!(
            manager.set_enabled(EXT_CLIPBOARD_ID, true),
            Err(NianovaError::Conflict(_))
        ));
        assert!(!service.is_active());
        assert!(service.state.read().storage.is_none());
    }

    #[test]
    fn rejected_index_replacement_keeps_old_image_and_thumbnail() {
        use nianova_ext_sdk::ExtBlobBucket;

        struct FailingIndex;
        impl ExtensionStorage for FailingIndex {
            fn get_setting_json(&self, _: &str) -> Result<Option<serde_json::Value>> {
                unreachable!()
            }
            fn set_setting_json(&self, _: &str, _: serde_json::Value) -> Result<()> {
                unreachable!()
            }
            fn remove_setting(&self, _: &str) -> Result<()> {
                unreachable!()
            }
            fn put_blob(&self, _: ExtBlobBucket, key: &str, _: &[u8]) -> Result<BlobRef> {
                assert_eq!(key, model::HISTORY_INDEX_KEY);
                Err(NianovaError::Platform("disk full".into()))
            }
            fn get_blob(&self, _: &BlobRef) -> Result<Option<Vec<u8>>> {
                unreachable!()
            }
            fn delete_blob(&self, _: &BlobRef) -> Result<()> {
                panic!("deleted image before index commit")
            }
        }

        let dir = TempDir::new().unwrap();
        let (_manager, service) =
            setup_manager(open_storage(&dir), Arc::new(MockClipboard::new()), None);
        service
            .ingest_outcome(
                ClipboardReadResult::Content {
                    sequence: 1,
                    payload: ClipboardPayload::ImagePng {
                        png_bytes: tiny_png(2, 2, [80, 90, 220, 255]),
                        width: 2,
                        height: 2,
                    },
                },
                42,
            )
            .unwrap();
        let original = service.snapshot_records(ClipboardFilter::Image, "");
        assert_eq!(original.len(), 1);
        service.state.write().records[0].approx_bytes = u64::MAX;
        let version = service.version();
        assert!(
            service
                .apply_settings(&FailingIndex, ClipboardSettings::default())
                .is_err()
        );
        assert_eq!(service.version(), version);
        assert_eq!(service.stats().0, 1);
        assert!(service.read_preview_image(&original[0]).is_some());
    }

    #[cfg(feature = "ui-gpui")]
    #[test]
    fn successive_setting_edits_merge_and_persist() {
        let dir = TempDir::new().unwrap();
        let (_manager, service) =
            setup_manager(open_storage(&dir), Arc::new(MockClipboard::new()), None);
        let storage = dir_storage_handle(&dir, &service);
        service
            .update_settings(storage.as_ref(), |settings| {
                settings.paste_after_select = false
            })
            .unwrap();
        service
            .update_settings(storage.as_ref(), |settings| settings.max_items = 500)
            .unwrap();
        let saved = store::load_settings(storage.as_ref()).unwrap();
        assert_eq!(service.settings(), saved);
        assert!(!saved.paste_after_select);
        assert_eq!(saved.max_items, 500);
    }

    #[test]
    fn delayed_read_from_old_activation_does_not_enter_new_history() {
        let dir = TempDir::new().unwrap();
        let (mut manager, service) =
            setup_manager(open_storage(&dir), Arc::new(MockClipboard::new()), None);
        let generation = Arc::clone(&service.state.read().active_flag);
        manager.set_enabled(EXT_CLIPBOARD_ID, false).unwrap();
        manager.set_enabled(EXT_CLIPBOARD_ID, true).unwrap();
        let outcome = ClipboardReadResult::Content {
            sequence: 1,
            payload: ClipboardPayload::Text("late".into()),
        };
        assert!(
            !service
                .ingest_for_generation(outcome.clone(), 42, &generation)
                .unwrap()
        );
        assert_eq!(service.stats().0, 0);
        assert!(service.ingest_outcome(outcome, 43).unwrap());
    }

    #[test]
    fn extension_lifecycle_permissions_hotkey_and_context_action() {
        let dir = TempDir::new().unwrap();
        let storage = open_storage(&dir);
        let clip = Arc::new(MockClipboard::new());
        let mon = Arc::new(MockMonitor::new());
        let (mut mgr, svc) = setup_manager(storage, clip.clone(), Some(mon.clone()));

        assert!(mgr.is_active(EXT_CLIPBOARD_ID));
        let hotkeys = mgr.hotkeys().list();
        assert_eq!(hotkeys.len(), 2);
        let clip_hk = hotkeys
            .iter()
            .find(|h| h.id == HOTKEY_CLIPBOARD_TOGGLE)
            .expect("clipboard hotkey must be registered");
        assert_eq!(clip_hk.current.display(), "Alt+V");

        let tray_entries = mgr.official_tray_entries();
        let tray_entry = tray_entries
            .iter()
            .find(|e| e.id == TRAY_CLIPBOARD_ENTRY)
            .expect("clipboard tray entry must be registered when enabled");
        assert_eq!(tray_entry.command_id, CMD_CLIPBOARD_TOGGLE);
        assert_eq!(tray_entry.label, "剪切板");
        assert_eq!(
            tray_entry.hotkey_hint.as_deref(),
            Some(DEFAULT_TOGGLE_HOTKEY)
        );
        assert_eq!(tray_entry.order, 30);

        let file = sample_file(r"C:\docs\demo.txt", false);
        let folder = sample_file(r"C:\docs", true);
        mgr.set_context_menu_policy(ContextMenuPolicy::default());
        let (_, _, grouped) = mgr.resolved_context_actions_for(&file);
        assert!(
            grouped
                .iter()
                .any(|a| a.action.id == ACTION_CLIPBOARD_COPY_FILE)
        );
        let (_, _, folder_grouped) = mgr.resolved_context_actions_for(&folder);
        assert!(
            !folder_grouped
                .iter()
                .any(|a| a.action.id == ACTION_CLIPBOARD_COPY_FILE)
        );

        // Context action rejects empty paths, writes file payload, records history immediately,
        // and suppresses the async echo with the same clipboard sequence number.
        assert!(svc.copy_file_path("   ").is_err());
        let expected_seq = clip.sequence_number();
        mgr.execute_command(CMD_CLIPBOARD_COPY_FILE, Some(r"C:\docs\demo.txt"))
            .unwrap();
        let expected_payload = ClipboardPayload::Files(vec![r"C:\docs\demo.txt".into()]);
        assert_eq!(*clip.writes.lock(), vec![expected_payload.clone()]);
        let files = svc.snapshot_records(ClipboardFilter::Files, "");
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].kind,
            ClipboardRecordKind::Files {
                paths: vec![r"C:\docs\demo.txt".into()],
            }
        );
        let first_updated_at = files[0].updated_at;
        assert!(
            !svc.ingest_outcome(
                ClipboardReadResult::Content {
                    payload: expected_payload,
                    sequence: expected_seq,
                },
                first_updated_at + 5_000,
            )
            .unwrap()
        );
        let files_after_echo = svc.snapshot_records(ClipboardFilter::Files, "");
        assert_eq!(files_after_echo.len(), 1);
        assert_eq!(files_after_echo[0].updated_at, first_updated_at);

        // Disabling AdvancedContextMenu hides copy_file while clipboard plugin remains active.
        mgr.set_enabled("official.context-menu", false).unwrap();
        assert!(mgr.resolved_context_actions_for(&file).2.is_empty());
        assert!(mgr.is_active(EXT_CLIPBOARD_ID));
        mgr.set_enabled("official.context-menu", true).unwrap();
        assert!(
            mgr.resolved_context_actions_for(&file)
                .2
                .iter()
                .any(|a| a.action.id == ACTION_CLIPBOARD_COPY_FILE)
        );

        // Disabling clipboard plugin cancels subscription, hides context action, keeps declared hotkey slot,
        // and rejects subsequent ingests.
        mgr.set_enabled(EXT_CLIPBOARD_ID, false).unwrap();
        assert!(!mgr.is_active(EXT_CLIPBOARD_ID));
        assert!(mon.cancelled.load(Ordering::SeqCst) >= 1);
        assert!(mgr.resolved_context_actions_for(&file).2.is_empty());
        assert!(
            !mgr.official_tray_entries()
                .iter()
                .any(|e| e.id == TRAY_CLIPBOARD_ENTRY)
        );
        let slots = mgr.all_hotkey_slots();
        let clip_slot = slots
            .iter()
            .find(|s| s.id == HOTKEY_CLIPBOARD_TOGGLE)
            .expect("disabled clipboard plugin must retain declared hotkey slot");
        assert!(!clip_slot.extension_enabled);
        assert_eq!(clip_slot.default.display(), "Alt+V");

        *clip.current.lock() = ClipboardReadResult::Content {
            payload: ClipboardPayload::Text("should not ingest".into()),
            sequence: 55,
        };
        mon.emit(55);
        assert!(
            !svc.ingest_outcome(clip.current.lock().clone(), 9999)
                .unwrap()
        );
        assert_eq!(svc.stats().0, 1);

        // Re-enabling restores hotkey, context action, and active listener idempotently.
        mgr.set_enabled(EXT_CLIPBOARD_ID, true).unwrap();
        mgr.set_enabled(EXT_CLIPBOARD_ID, true).unwrap();
        let restored_hotkeys = mgr.hotkeys().list();
        assert_eq!(restored_hotkeys.len(), 2);
        assert!(
            restored_hotkeys
                .iter()
                .any(|h| h.id == HOTKEY_CLIPBOARD_TOGGLE && h.current.display() == "Alt+V")
        );
        assert_eq!(
            mgr.resolved_context_actions_for(&file)
                .2
                .iter()
                .filter(|a| a.action.id == ACTION_CLIPBOARD_COPY_FILE)
                .count(),
            1
        );
        assert_eq!(
            mgr.official_tray_entries()
                .iter()
                .filter(|e| e.id == TRAY_CLIPBOARD_ENTRY)
                .count(),
            1
        );
    }
}
