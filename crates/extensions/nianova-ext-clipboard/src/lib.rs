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
    HOTKEY_CLIPBOARD_TOGGLE, INLINE_TEXT_MAX_BYTES, MAX_IMAGE_MB_PRESETS, MAX_ITEMS_PRESETS,
    MAX_MAX_IMAGE_MB, MAX_MAX_ITEMS, MAX_MAX_STORAGE_MB, MAX_MAX_TEXT_KB, MAX_STORAGE_MB_PRESETS,
    MIN_MAX_IMAGE_MB, MIN_MAX_ITEMS, MIN_MAX_STORAGE_MB, MIN_MAX_TEXT_KB, compute_payload_hash,
    filter_records, format_bytes, format_short_time, make_thumbnail_png, select_eviction_ids,
    single_line_preview, truncate_utf8_bytes,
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

    /// Reads the full text of a text record on demand (externalized blobs are loaded from storage).
    pub fn read_full_text(&self, record: &ClipboardRecord) -> Option<String> {
        let ClipboardRecordKind::Text {
            text, text_blob, ..
        } = &record.kind
        else {
            return None;
        };
        match text_blob {
            Some(blob) => {
                let storage = self.state.read().storage.clone()?;
                store::read_text_blob(storage.as_ref(), blob)
            }
            None => Some(text.clone()),
        }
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

    fn extract_indexed(
        records: &mut Vec<ClipboardRecord>,
        mut should_remove: impl FnMut(&ClipboardRecord) -> bool,
    ) -> Vec<(usize, ClipboardRecord)> {
        let old = std::mem::take(records);
        let mut kept = Vec::with_capacity(old.len());
        let mut removed = Vec::new();
        for (idx, rec) in old.into_iter().enumerate() {
            if should_remove(&rec) {
                removed.push((idx, rec));
            } else {
                kept.push(rec);
            }
        }
        *records = kept;
        removed
    }

    /// Re-inserts extracted `(original_index, record)` pairs in ascending index order so the
    /// resulting vector matches the pre-extraction order exactly.
    fn restore_indexed(records: &mut Vec<ClipboardRecord>, removed: Vec<(usize, ClipboardRecord)>) {
        for (idx, rec) in removed {
            let pos = idx.min(records.len());
            records.insert(pos, rec);
        }
    }

    fn prune_records(
        records: &mut Vec<ClipboardRecord>,
        settings: &ClipboardSettings,
    ) -> Vec<(usize, ClipboardRecord)> {
        let evict_ids = select_eviction_ids(records, settings);
        if evict_ids.is_empty() {
            return Vec::new();
        }
        let ids: std::collections::HashSet<_> = evict_ids.into_iter().collect();
        Self::extract_indexed(records, |rec| ids.contains(&rec.id))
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

    /// Same commit-before-unlink semantics as `persist_records` for indexed eviction lists.
    fn persist_indexed_records(
        storage: &dyn ExtensionStorage,
        records: &[ClipboardRecord],
        evicted: &[(usize, ClipboardRecord)],
    ) -> Result<()> {
        store::save_index(storage, records)?;
        for (_, rec) in evicted {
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
        // Fast path for dedup updates: mutate only the timestamp under a short write lock and
        // roll it back if index persistence fails.
        {
            let mut st = self.state.write();
            if !st.active_flag.load(Ordering::Acquire) {
                return Ok(false);
            }
            if let Some(pos) = st.records.iter().position(|r| r.hash == hash) {
                if !settings.dedup_update_time {
                    return Ok(false);
                }
                let prev_updated = st.records[pos].updated_at;
                st.records[pos].updated_at = now_ms;
                if let Err(err) = store::save_index(storage, &st.records) {
                    st.records[pos].updated_at = prev_updated;
                    return Err(err);
                }
                st.version = st.version.wrapping_add(1);
                return Ok(true);
            }
        }

        let hash_prefix = &hash[..16];
        // Blob writes run outside the state lock; only record metadata enters `st.records`.
        let (kind, approx_bytes) = match normalized_payload {
            ClipboardPayload::Text(raw) => {
                let (full_text, truncated) = truncate_utf8_bytes(&raw, settings.max_text_bytes());
                let char_count = full_text.chars().count();
                let bytes = full_text.len() as u64;
                if full_text.len() <= INLINE_TEXT_MAX_BYTES {
                    (
                        ClipboardRecordKind::Text {
                            text: full_text,
                            char_count,
                            truncated,
                            text_blob: None,
                        },
                        bytes,
                    )
                } else {
                    let text_blob = store::put_text_blob(storage, hash_prefix, &full_text)?;
                    let (preview, _) =
                        truncate_utf8_bytes(&full_text, model::TEXT_PREVIEW_MAX_BYTES);
                    (
                        ClipboardRecordKind::Text {
                            text: preview,
                            char_count,
                            truncated,
                            text_blob: Some(text_blob),
                        },
                        bytes,
                    )
                }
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
        let new_id = record.id.clone();

        let mut st = self.state.write();
        if !st.active_flag.load(Ordering::Acquire) {
            store::delete_record_blobs(storage, &record, &st.records);
            return Ok(false);
        }
        st.records.push(record);
        let mut evicted = Self::prune_records(&mut st.records, settings);
        if let Err(err) = Self::persist_indexed_records(storage, &st.records, &evicted) {
            // Roll back in-memory state to the exact pre-transaction order before cleaning up
            // blobs written by this uncommitted transaction.
            let new_record = st
                .records
                .iter()
                .position(|r| r.id == new_id)
                .map(|pos| st.records.remove(pos))
                .or_else(|| {
                    evicted
                        .iter()
                        .position(|(_, r)| r.id == new_id)
                        .map(|p| evicted.remove(p).1)
                });
            Self::restore_indexed(&mut st.records, evicted);
            if let Some(new_record) = new_record {
                store::delete_record_blobs(storage, &new_record, &st.records);
            }
            return Err(err);
        }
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
            ClipboardRecordKind::Text {
                text, text_blob, ..
            } => {
                if let Some(blob) = text_blob {
                    let Some(storage) = storage else {
                        return Err(NianovaError::Platform(
                            "clipboard storage unavailable".into(),
                        ));
                    };
                    let full_text = store::read_text_blob(storage.as_ref(), &blob)
                        .ok_or_else(|| NianovaError::NotFound("文本内容已丢失或被清理".into()))?;
                    ClipboardPayload::Text(full_text)
                } else {
                    ClipboardPayload::Text(text)
                }
            }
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

        let mut st = self.state.write();
        let Some(pos) = st.records.iter().position(|r| r.id == record_id) else {
            return Err(NianovaError::NotFound(format!(
                "clipboard item {record_id}"
            )));
        };
        let prev_pinned = st.records[pos].pinned;
        st.records[pos].pinned = !prev_pinned;
        if let Err(err) = store::save_index(storage.as_ref(), &st.records) {
            st.records[pos].pinned = prev_pinned;
            return Err(err);
        }
        st.version = st.version.wrapping_add(1);
        Ok(!prev_pinned)
    }

    /// Deletes a single clipboard record and cleans up unreferenced image and text blobs.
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

        let mut st = self.state.write();
        let Some(pos) = st.records.iter().position(|r| r.id == record_id) else {
            return Ok(false);
        };
        let removed = st.records.remove(pos);
        if let Err(err) = Self::persist_records(
            storage.as_ref(),
            &st.records,
            std::slice::from_ref(&removed),
        ) {
            st.records.insert(pos, removed);
            return Err(err);
        }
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

        let mut st = self.state.write();
        let removed = Self::extract_indexed(&mut st.records, |rec| !rec.pinned);
        if removed.is_empty() {
            return Ok(0);
        }
        let count = removed.len();
        if let Err(err) = Self::persist_indexed_records(storage.as_ref(), &st.records, &removed) {
            Self::restore_indexed(&mut st.records, removed);
            return Err(err);
        }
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
        let mut st = self.state.write();
        let evicted = Self::prune_records(&mut st.records, &next_settings);
        let pruned = evicted.len();
        if pruned > 0
            && let Err(err) = Self::persist_indexed_records(storage, &st.records, &evicted)
        {
            Self::restore_indexed(&mut st.records, evicted);
            return Err(err);
        }

        st.settings = next_settings;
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
        let mut records = store::load_index(storage.as_ref())?;
        let mut migrated_text = false;
        for rec in &mut records {
            if let ClipboardRecordKind::Text {
                text,
                text_blob: text_blob_slot @ None,
                ..
            } = &mut rec.kind
                && text.len() > INLINE_TEXT_MAX_BYTES
            {
                let hash_prefix = rec.hash.get(..16).unwrap_or(rec.hash.as_str());
                match store::put_text_blob(storage.as_ref(), hash_prefix, text) {
                    Ok(blob) => {
                        let (preview, _) = truncate_utf8_bytes(text, model::TEXT_PREVIEW_MAX_BYTES);
                        *text = preview;
                        *text_blob_slot = Some(blob);
                        migrated_text = true;
                    }
                    Err(err) => {
                        tracing::warn!(key = %rec.hash, error = %err, "failed to externalize legacy inline clipboard text");
                    }
                }
            }
        }
        if migrated_text {
            store::save_index(storage.as_ref(), &records)?;
        }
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

#[cfg(test)]
mod phase_m3_clipboard_tests {
    use super::*;
    use nianova_ext_sdk::{
        BlobRef, ExtBlobBucket, HostCapability, HostFileReader, HostThumbnailProvider,
        PreviewProvider, SearchProvider, SettingField, StorageBucket,
    };
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    struct MemStorage {
        blobs: StdMutex<HashMap<(ExtBlobBucket, String), Vec<u8>>>,
        settings: StdMutex<HashMap<String, serde_json::Value>>,
        fail_index_write: AtomicBool,
        fail_text_blob_write: AtomicBool,
    }

    impl MemStorage {
        fn new() -> Self {
            Self {
                blobs: StdMutex::new(HashMap::new()),
                settings: StdMutex::new(HashMap::new()),
                fail_index_write: AtomicBool::new(false),
                fail_text_blob_write: AtomicBool::new(false),
            }
        }

        fn has_blob(&self, bucket: ExtBlobBucket, key: &str) -> bool {
            self.blobs
                .lock()
                .unwrap()
                .contains_key(&(bucket, key.to_owned()))
        }

        fn blob_bytes(&self, blob: &BlobRef) -> Option<Vec<u8>> {
            let bucket = match blob.bucket {
                StorageBucket::Data => ExtBlobBucket::Data,
                StorageBucket::Cache => ExtBlobBucket::Cache,
                _ => ExtBlobBucket::Data,
            };
            self.blobs
                .lock()
                .unwrap()
                .get(&(bucket, blob.key.clone()))
                .cloned()
        }
    }

    impl ExtensionStorage for MemStorage {
        fn get_setting_json(&self, key: &str) -> Result<Option<serde_json::Value>> {
            Ok(self.settings.lock().unwrap().get(key).cloned())
        }

        fn set_setting_json(&self, key: &str, value: serde_json::Value) -> Result<()> {
            self.settings.lock().unwrap().insert(key.to_owned(), value);
            Ok(())
        }

        fn remove_setting(&self, key: &str) -> Result<()> {
            self.settings.lock().unwrap().remove(key);
            Ok(())
        }

        fn put_blob(&self, bucket: ExtBlobBucket, key: &str, bytes: &[u8]) -> Result<BlobRef> {
            if key == model::HISTORY_INDEX_KEY && self.fail_index_write.load(Ordering::SeqCst) {
                return Err(NianovaError::Storage("forced index write failure".into()));
            }
            if key.starts_with("txt-") && self.fail_text_blob_write.load(Ordering::SeqCst) {
                return Err(NianovaError::Storage(
                    "forced text blob write failure".into(),
                ));
            }
            self.blobs
                .lock()
                .unwrap()
                .insert((bucket, key.to_owned()), bytes.to_vec());
            let storage_bucket = match bucket {
                ExtBlobBucket::Data => StorageBucket::Data,
                ExtBlobBucket::Cache => StorageBucket::Cache,
            };
            Ok(BlobRef {
                bucket: storage_bucket,
                namespace: EXT_CLIPBOARD_ID.to_owned(),
                key: key.to_owned(),
            })
        }

        fn get_blob(&self, blob: &BlobRef) -> Result<Option<Vec<u8>>> {
            Ok(self.blob_bytes(blob))
        }

        fn delete_blob(&self, blob: &BlobRef) -> Result<()> {
            let bucket = match blob.bucket {
                StorageBucket::Data => ExtBlobBucket::Data,
                StorageBucket::Cache => ExtBlobBucket::Cache,
                _ => ExtBlobBucket::Data,
            };
            self.blobs
                .lock()
                .unwrap()
                .remove(&(bucket, blob.key.clone()));
            Ok(())
        }
    }

    struct RecordingClipboard {
        writes: StdMutex<Vec<ClipboardPayload>>,
        next_seq: AtomicU64,
        paste_calls: AtomicU64,
    }

    impl RecordingClipboard {
        fn new() -> Self {
            Self {
                writes: StdMutex::new(Vec::new()),
                next_seq: AtomicU64::new(1000),
                paste_calls: AtomicU64::new(0),
            }
        }

        fn written_texts(&self) -> Vec<String> {
            self.writes
                .lock()
                .unwrap()
                .iter()
                .filter_map(|p| match p {
                    ClipboardPayload::Text(t) => Some(t.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    impl HostClipboard for RecordingClipboard {
        fn write_text(&self, text: &str) -> Result<()> {
            self.writes
                .lock()
                .unwrap()
                .push(ClipboardPayload::Text(text.to_owned()));
            Ok(())
        }

        fn write_payload(&self, payload: &ClipboardPayload) -> Result<u32> {
            self.writes.lock().unwrap().push(payload.clone());
            Ok(self.next_seq.fetch_add(1, Ordering::SeqCst) as u32)
        }

        fn read_current(&self) -> Result<ClipboardReadResult> {
            Ok(ClipboardReadResult::Empty)
        }

        fn sequence_number(&self) -> u32 {
            self.next_seq.load(Ordering::SeqCst) as u32
        }

        fn paste_to_target(&self, _target_hwnd: Option<isize>) -> Result<bool> {
            self.paste_calls.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
    }

    struct NullNotifier;

    impl HostNotifier for NullNotifier {
        fn notify(&self, _message: &str) {}
    }

    struct TestHost {
        storage: Arc<MemStorage>,
        clipboard: Arc<RecordingClipboard>,
        notifier: Arc<dyn HostNotifier>,
    }

    impl TestHost {
        fn new(storage: Arc<MemStorage>, clipboard: Arc<RecordingClipboard>) -> Self {
            Self {
                storage,
                clipboard,
                notifier: Arc::new(NullNotifier),
            }
        }
    }

    impl ExtensionHost for TestHost {
        fn extension_id(&self) -> &str {
            EXT_CLIPBOARD_ID
        }
        fn register_command(&mut self, _c: CommandContribution) -> Result<()> {
            Ok(())
        }
        fn register_hotkey(&mut self, _h: HotkeyContribution) -> Result<()> {
            Ok(())
        }
        fn register_search_provider(&mut self, _p: Arc<dyn SearchProvider>) -> Result<()> {
            Ok(())
        }
        fn register_context_action(&mut self, _c: ContextActionContribution) -> Result<()> {
            Ok(())
        }
        fn register_preview_provider(&mut self, _p: Arc<dyn PreviewProvider>) -> Result<()> {
            Ok(())
        }
        fn register_tray_entry(&mut self, _t: TrayEntryContribution) -> Result<()> {
            Ok(())
        }
        fn register_settings_schema(&mut self, _f: Vec<SettingField>) -> Result<()> {
            Ok(())
        }
        fn claim_capability(&mut self, _c: HostCapability) -> Result<()> {
            Ok(())
        }
        fn storage(&self) -> &dyn ExtensionStorage {
            self.storage.as_ref()
        }
        fn clipboard(&self) -> Result<Arc<dyn HostClipboard>> {
            Ok(self.clipboard.clone())
        }
        fn clipboard_reader(&self) -> Result<Arc<dyn HostClipboard>> {
            Ok(self.clipboard.clone())
        }
        fn storage_handle(&self) -> Result<Arc<dyn ExtensionStorage>> {
            Ok(self.storage.clone())
        }
        fn file_reader(&self) -> Result<Arc<dyn HostFileReader>> {
            Err(NianovaError::PermissionDenied("not needed".into()))
        }
        fn thumbnail_provider(&self) -> Result<Arc<dyn HostThumbnailProvider>> {
            Err(NianovaError::PermissionDenied("not needed".into()))
        }
        fn notifier(&self) -> Arc<dyn HostNotifier> {
            self.notifier.clone()
        }
        fn emit_command(&self, _id: &str, _p: Option<&str>) -> Result<()> {
            Ok(())
        }
    }

    fn activated_service(
        storage: Arc<MemStorage>,
        clipboard: Arc<RecordingClipboard>,
    ) -> Arc<ClipboardService> {
        let ext = ClipboardExtension::new();
        let mut host = TestHost::new(storage, clipboard);
        ext.activate(&mut host)
            .expect("clipboard activation failed");
        ext.service()
    }

    fn records_of(svc: &ClipboardService) -> Vec<ClipboardRecord> {
        svc.state.read().records.clone()
    }

    fn ingest_text(svc: &ClipboardService, text: &str, now_ms: i64) -> bool {
        svc.state.write().last_self_write = None;
        svc.ingest_outcome(
            ClipboardReadResult::Content {
                payload: ClipboardPayload::Text(text.to_owned()),
                sequence: 0,
            },
            now_ms,
        )
        .expect("ingest_text failed")
    }

    fn text_parts(kind: &ClipboardRecordKind) -> (&str, Option<&BlobRef>, usize, bool) {
        match kind {
            ClipboardRecordKind::Text {
                text,
                text_blob,
                char_count,
                truncated,
            } => (text.as_str(), text_blob.as_ref(), *char_count, *truncated),
            _ => panic!("expected text record"),
        }
    }

    fn assert_logical_blob_ref(blob: &BlobRef) {
        assert_eq!(blob.bucket, StorageBucket::Data);
        assert_eq!(blob.namespace, EXT_CLIPBOARD_ID);
        assert!(blob.key.starts_with("txt-") && blob.key.ends_with(".txt"));
        assert!(!blob.key.contains('/') && !blob.key.contains('\\') && !blob.key.contains(':'));
    }

    #[test]
    fn m3_inline_threshold_4096_vs_4097_and_multibyte_boundaries() {
        assert_eq!(INLINE_TEXT_MAX_BYTES, 4096);
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip);

        // Exactly 4096 B stays inline.
        let s4096 = "a".repeat(4096);
        assert!(ingest_text(&svc, &s4096, 100));
        let rec4096 = records_of(&svc)
            .into_iter()
            .find(|r| r.approx_bytes == 4096)
            .unwrap();
        let (text, blob, chars, _) = text_parts(&rec4096.kind);
        assert!(blob.is_none(), "4096 B must remain inline");
        assert_eq!(text.len(), 4096);
        assert_eq!(chars, 4096);

        // 4097 B goes to external Data blob.
        let s4097 = "b".repeat(4097);
        assert!(ingest_text(&svc, &s4097, 200));
        let rec4097 = records_of(&svc)
            .into_iter()
            .find(|r| r.approx_bytes == 4097)
            .unwrap();
        let (preview, blob, chars, _) = text_parts(&rec4097.kind);
        let blob = blob.expect("4097 B must be externalized");
        assert_logical_blob_ref(blob);
        assert!(preview.len() <= 512);
        assert_eq!(preview, &s4097[..preview.len()]);
        assert_eq!(chars, 4097);
        assert_eq!(rec4097.approx_bytes, 4097);

        // Multi-byte UTF-8: 4093 ASCII + 3-byte char = exactly 4096 B stays inline.
        let mb4096 = format!("{}{}", "c".repeat(4093), "汉");
        assert_eq!(mb4096.len(), 4096);
        assert!(ingest_text(&svc, &mb4096, 300));
        let r_mb4096 = records_of(&svc)
            .into_iter()
            .find(|r| matches!(&r.kind, ClipboardRecordKind::Text { text, .. } if text.as_str() == mb4096.as_str()))
            .unwrap();
        assert!(text_parts(&r_mb4096.kind).1.is_none());
        assert_eq!(text_parts(&r_mb4096.kind).0.len(), 4096);

        // 4094 ASCII + 3-byte char = 4097 B externalized, full text exact.
        let mb4097 = format!("{}{}", "d".repeat(4094), "汉");
        assert_eq!(mb4097.len(), 4097);
        assert!(ingest_text(&svc, &mb4097, 400));
        let r_mb4097 = records_of(&svc)
            .into_iter()
            .find(|r| r.approx_bytes == 4097 && r.id != rec4097.id)
            .unwrap();
        let (mb_preview, mb_blob, _, _) = text_parts(&r_mb4097.kind);
        assert!(mb_preview.len() <= 512);
        assert!(mb_blob.is_some());
        assert_eq!(r_mb4097.approx_bytes, 4097);
        assert_eq!(
            svc.read_full_text(&r_mb4097).as_deref(),
            Some(mb4097.as_str())
        );

        // Byte 512 lands inside a multi-byte char (511 ASCII + 3-byte char) in an externalized text.
        let straddle = format!("{}{}", "e".repeat(511), "汉".repeat(1500));
        assert!(straddle.len() > INLINE_TEXT_MAX_BYTES);
        assert!(ingest_text(&svc, &straddle, 500));
        let r_straddle = records_of(&svc)
            .into_iter()
            .find(|r| r.approx_bytes == straddle.len() as u64)
            .unwrap();
        assert!(text_parts(&r_straddle.kind).1.is_some());
        let (sp, _, _, _) = text_parts(&r_straddle.kind);
        assert!(sp.len() <= 512);
        assert_eq!(sp, "e".repeat(511));
        assert_eq!(
            svc.read_full_text(&r_straddle).as_deref(),
            Some(straddle.as_str())
        );
    }

    #[test]
    fn m3_copy_and_read_full_text_restore_externalized_content() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage, clip.clone());

        let body = format!("前缀中文标注 {}/混排", "0123456789abcdef".repeat(400)); // > 4097 B
        assert!(ingest_text(&svc, &body, 1000));
        let rec = records_of(&svc).into_iter().next().unwrap();
        assert!(text_parts(&rec.kind).1.is_some());

        assert_eq!(svc.read_full_text(&rec).as_deref(), Some(body.as_str()));

        // Copy (no paste)
        svc.copy_or_paste_record(&rec.id, false, None).unwrap();
        assert_eq!(
            clip.written_texts().last().map(String::as_str),
            Some(body.as_str())
        );
        assert_eq!(clip.paste_calls.load(Ordering::SeqCst), 0);

        // Paste (writes + pastes to target)
        svc.copy_or_paste_record(&rec.id, true, Some(12345))
            .unwrap();
        assert_eq!(
            clip.written_texts().last().map(String::as_str),
            Some(body.as_str())
        );
        assert_eq!(clip.paste_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn m3_missing_text_blob_copy_errors_without_writing_preview() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip.clone());

        let body = "Z".repeat(6000);
        assert!(ingest_text(&svc, &body, 1000));
        let rec = records_of(&svc).into_iter().next().unwrap();
        let (_, blob, _, _) = text_parts(&rec.kind);
        let blob = blob.unwrap().clone();
        assert!(storage.has_blob(ExtBlobBucket::Data, &blob.key));

        // Manually delete external text blob from storage.
        storage.delete_blob(&blob).unwrap();
        assert!(!storage.has_blob(ExtBlobBucket::Data, &blob.key));

        assert_eq!(svc.read_full_text(&rec), None);
        assert!(svc.copy_or_paste_record(&rec.id, false, None).is_err());
        assert!(svc.copy_or_paste_record(&rec.id, true, None).is_err());
        assert!(
            clip.writes.lock().unwrap().is_empty(),
            "clipboard must NOT be written with truncated preview when blob is missing"
        );
        assert_eq!(clip.paste_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn m3_shared_text_blob_reference_counted_deletion() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip.clone());

        let body = "S".repeat(5000);
        assert!(ingest_text(&svc, &body, 1000));
        let rec1 = records_of(&svc).into_iter().next().unwrap();
        let blob = text_parts(&rec1.kind).1.unwrap().clone();

        // Insert a second distinct record sharing the exact same text_blob ref.
        let mut rec2 = rec1.clone();
        rec2.id = "shared-second".to_owned();
        rec2.hash = "e".repeat(64);
        rec2.updated_at = 2000;
        {
            let mut st = svc.state.write();
            st.records.push(rec2.clone());
            let records = st.records.clone();
            store::save_index(storage.as_ref(), &records).unwrap();
        }

        // Deleting first record must NOT delete the still-referenced blob.
        assert!(svc.delete_record(&rec1.id).unwrap());
        assert!(storage.has_blob(ExtBlobBucket::Data, &blob.key));
        svc.copy_or_paste_record(&rec2.id, false, None).unwrap();
        assert_eq!(
            clip.written_texts().last().map(String::as_str),
            Some(body.as_str())
        );

        // Deleting the second (last referencing) record cleans up the blob.
        assert!(svc.delete_record(&rec2.id).unwrap());
        assert!(!storage.has_blob(ExtBlobBucket::Data, &blob.key));
    }

    #[test]
    fn m3_pinned_external_text_survives_clear_and_lru_with_blob_intact() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip.clone());

        let pinned_body = format!("pinned-{}", "P".repeat(6000));
        let unpinned1 = format!("u1-{}", "U".repeat(6000));
        let unpinned2 = format!("u2-{}", "V".repeat(6000));
        assert!(ingest_text(&svc, &unpinned1, 1000));
        assert!(ingest_text(&svc, &pinned_body, 2000));
        assert!(ingest_text(&svc, &unpinned2, 3000));

        let all = records_of(&svc);
        let pinned_rec = all
            .iter()
            .find(|r| matches!(&r.kind, ClipboardRecordKind::Text { text, .. } if text.starts_with("pinned-")))
            .unwrap()
            .clone();
        assert!(svc.toggle_pin(&pinned_rec.id).unwrap());
        let pinned_blob = text_parts(&pinned_rec.kind).1.unwrap().clone();

        // clear_unpinned removes both unpinned externalized records and their blobs, keeps pinned.
        assert_eq!(svc.clear_unpinned().unwrap(), 2);
        assert_eq!(records_of(&svc).len(), 1);
        assert!(storage.has_blob(ExtBlobBucket::Data, &pinned_blob.key));
        assert_eq!(
            svc.read_full_text(&pinned_rec).as_deref(),
            Some(pinned_body.as_str())
        );
        for rec in &all {
            if rec.id != pinned_rec.id {
                let ub = text_parts(&rec.kind).1.unwrap();
                assert!(
                    !storage.has_blob(ExtBlobBucket::Data, &ub.key),
                    "evicted unpinned text blob should be deleted"
                );
            }
        }

        // Now LRU eviction via tightened max_items=1 also preserves the pinned external text & blob.
        for i in 0..3 {
            assert!(ingest_text(
                &svc,
                &format!("lru-{i}-{}", "W".repeat(5000)),
                4000 + i
            ));
        }
        assert_eq!(records_of(&svc).len(), 4);
        let mut next_settings = svc.settings();
        next_settings.max_items = 1;
        let pruned = svc
            .apply_settings(storage.as_ref(), next_settings)
            .expect("apply_settings prune should succeed");
        assert_eq!(pruned, 3);
        let remaining = records_of(&svc);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, pinned_rec.id);
        assert!(storage.has_blob(ExtBlobBucket::Data, &pinned_blob.key));
        svc.copy_or_paste_record(&pinned_rec.id, false, None)
            .unwrap();
        assert_eq!(
            clip.written_texts().last().map(String::as_str),
            Some(pinned_body.as_str())
        );
    }

    fn seed_legacy_index(storage: &MemStorage, legacy_text: &str) -> ClipboardRecord {
        let rec = ClipboardRecord {
            id: "legacy-record-1".into(),
            hash: compute_payload_hash(&ClipboardPayload::Text(legacy_text.to_owned())),
            kind: ClipboardRecordKind::Text {
                text: legacy_text.to_owned(),
                char_count: legacy_text.chars().count(),
                truncated: false,
                text_blob: None,
            },
            pinned: false,
            created_at: 10,
            updated_at: 20,
            approx_bytes: legacy_text.len() as u64,
        };
        let bytes = serde_json::to_vec(&vec![rec.clone()]).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("text_blob"),
            "legacy fixture must not contain text_blob field"
        );
        storage
            .put_blob(ExtBlobBucket::Data, model::HISTORY_INDEX_KEY, &bytes)
            .unwrap();
        rec
    }

    #[test]
    fn m3_legacy_10kib_inline_text_migrated_on_activate() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let legacy_text = "汉".repeat(3500); // 10,500 bytes UTF-8
        assert_eq!(legacy_text.len(), 10500);
        seed_legacy_index(&storage, &legacy_text);

        let svc = activated_service(storage.clone(), clip.clone());
        let records = records_of(&svc);
        assert_eq!(records.len(), 1);
        let (preview, blob, chars, _) = text_parts(&records[0].kind);
        assert!(preview.len() <= 512);
        assert!(
            blob.is_some(),
            "legacy >4KiB inline text should be externalized"
        );
        assert_eq!(chars, 3500);
        assert_eq!(records[0].approx_bytes, 10500);
        assert_logical_blob_ref(blob.unwrap());

        // Persisted index must also hold the compact preview + text_blob (not re-bloating history-index.json).
        let saved = store::load_index(storage.as_ref()).unwrap();
        assert_eq!(text_parts(&saved[0].kind).0.len(), preview.len());
        assert!(text_parts(&saved[0].kind).1.is_some());

        // Full copy restores original 10.5 KiB content.
        assert_eq!(
            svc.read_full_text(&records[0]).as_deref(),
            Some(legacy_text.as_str())
        );
        svc.copy_or_paste_record(&records[0].id, false, None)
            .unwrap();
        assert_eq!(
            clip.written_texts().last().map(String::as_str),
            Some(legacy_text.as_str())
        );
    }

    #[test]
    fn m3_legacy_migration_blob_write_failure_still_activates_with_inline_intact() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let legacy_text = "汉".repeat(3500);
        seed_legacy_index(&storage, &legacy_text);
        storage.fail_text_blob_write.store(true, Ordering::SeqCst);

        let svc = activated_service(storage.clone(), clip.clone());
        let records = records_of(&svc);
        assert_eq!(records.len(), 1);
        let (text, blob, _, _) = text_parts(&records[0].kind);
        assert!(
            blob.is_none(),
            "failed externalization must leave text_blob None"
        );
        assert_eq!(
            text,
            legacy_text.as_str(),
            "failed externalization must keep original inline text, not truncate it"
        );

        assert_eq!(
            svc.read_full_text(&records[0]).as_deref(),
            Some(legacy_text.as_str())
        );
        svc.copy_or_paste_record(&records[0].id, false, None)
            .unwrap();
        assert_eq!(
            clip.written_texts().last().map(String::as_str),
            Some(legacy_text.as_str())
        );
    }

    struct RollbackFixture {
        svc: Arc<ClipboardService>,
        storage: Arc<MemStorage>,
        before_records: Vec<ClipboardRecord>,
        before_version: u64,
        existing_text_blobs: Vec<(BlobRef, Vec<u8>)>,
    }

    impl RollbackFixture {
        fn assert_unchanged(&self, label: &str) {
            let st = self.svc.state.read();
            let actual_ids: Vec<&str> = st.records.iter().map(|r| r.id.as_str()).collect();
            let expected_ids: Vec<&str> =
                self.before_records.iter().map(|r| r.id.as_str()).collect();
            assert_eq!(
                actual_ids, expected_ids,
                "{label}: record id sequence changed after failed write"
            );
            assert!(
                st.records == self.before_records,
                "{label}: record contents changed after failed write"
            );
            assert_eq!(
                st.version, self.before_version,
                "{label}: version changed after failed write"
            );
            drop(st);
            for (blob, bytes) in &self.existing_text_blobs {
                assert_eq!(
                    self.storage.blob_bytes(blob).as_deref(),
                    Some(bytes.as_slice()),
                    "{label}: existing blob {} must remain intact",
                    blob.key
                );
            }
        }
    }

    fn setup_rollback_fixture() -> RollbackFixture {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip);

        // Interleave unpinned (large externalized / small inline) and pinned records.
        let specs = [
            ("u-large-1-".to_owned(), "L".repeat(5000), 1000_i64, false),
            ("p-large-1-".to_owned(), "M".repeat(5000), 2000, true),
            (
                "inline-1".to_owned(),
                "small inline text one".to_owned(),
                3000,
                false,
            ),
            (
                "p-small".to_owned(),
                "small pinned text".to_owned(),
                4000,
                true,
            ),
            ("u-large-2-".to_owned(), "N".repeat(5000), 5000, false),
        ];
        for (idx, (prefix, tail, ts, pinned)) in specs.into_iter().enumerate() {
            assert!(ingest_text(&svc, &(prefix + &tail), ts));
            let _ = idx;
            let last_id = {
                // Find record by updated_at for deterministic targeting
                svc.state
                    .read()
                    .records
                    .iter()
                    .find(|r| r.updated_at == ts)
                    .unwrap()
                    .id
                    .clone()
            };
            if pinned {
                assert!(svc.toggle_pin(&last_id).unwrap());
            }
        }

        // Constrain max_items to current length (5) so a new ingest also triggers LRU eviction on rollback.
        svc.state.write().settings.max_items = 5;

        let st = svc.state.read();
        let before_records = st.records.clone();
        assert_eq!(before_records.len(), 5);
        assert!(
            !before_records
                .iter()
                .find(|r| r.updated_at == 1000)
                .unwrap()
                .pinned
        );
        let before_version = st.version;
        drop(st);

        let mut existing_text_blobs = Vec::new();
        for rec in &before_records {
            if let Some(blob) = text_parts(&rec.kind).1 {
                let bytes = storage
                    .blob_bytes(blob)
                    .expect("blob must exist before test");
                existing_text_blobs.push((blob.clone(), bytes));
            }
        }
        assert_eq!(existing_text_blobs.len(), 3);

        RollbackFixture {
            svc,
            storage,
            before_records,
            before_version,
            existing_text_blobs,
        }
    }

    #[test]
    fn m3_rollback_ingest_new_with_eviction_on_index_failure() {
        let f = setup_rollback_fixture();
        f.storage.fail_index_write.store(true, Ordering::SeqCst);
        let text = format!("brand-new-large-{}", "Q".repeat(5000));
        let outcome = svc_ingest_result(&f.svc, &text, 9000);
        assert!(
            outcome.is_err(),
            "ingest must return Err when index write fails"
        );
        f.assert_unchanged("ingest_new_with_eviction");
    }

    fn svc_ingest_result(svc: &ClipboardService, text: &str, now_ms: i64) -> Result<bool> {
        svc.state.write().last_self_write = None;
        svc.ingest_outcome(
            ClipboardReadResult::Content {
                payload: ClipboardPayload::Text(text.to_owned()),
                sequence: 0,
            },
            now_ms,
        )
    }

    #[test]
    fn m3_rollback_ingest_dedup_update_time_on_index_failure() {
        let f = setup_rollback_fixture();
        f.svc.state.write().settings.dedup_update_time = true;
        let target_text = f
            .before_records
            .iter()
            .find(|r| r.updated_at == 3000)
            .and_then(|r| f.svc.read_full_text(r))
            .unwrap();
        // Positive control: same payload updates updated_at via dedup path (not new record insert).
        let before_count = records_of(&f.svc).len();
        assert!(ingest_text(&f.svc, &target_text, 55555));
        assert_eq!(
            records_of(&f.svc).len(),
            before_count,
            "dedup must not insert a new record"
        );
        assert_eq!(
            f.svc
                .state
                .read()
                .records
                .iter()
                .find(|r| r.updated_at == 55555)
                .map(|r| r.id.as_str()),
            f.before_records
                .iter()
                .find(|r| r.updated_at == 3000)
                .map(|r| r.id.as_str())
        );

        // Now verify rollback on dedup update-time write failure against fresh snapshot.
        let snapshot_records = records_of(&f.svc);
        let snapshot_version = f.svc.state.read().version;
        f.storage.fail_index_write.store(true, Ordering::SeqCst);
        let res = svc_ingest_result(&f.svc, &target_text, 77777);
        assert!(
            res.is_err(),
            "dedup update-time ingest must fail on index failure"
        );
        assert_eq!(f.svc.state.read().version, snapshot_version);
        assert!(records_of(&f.svc) == snapshot_records);
        for (blob, bytes) in &f.existing_text_blobs {
            assert_eq!(
                f.storage.blob_bytes(blob).as_deref(),
                Some(bytes.as_slice())
            );
        }
    }

    #[test]
    fn m3_rollback_toggle_pin_on_index_failure() {
        let f = setup_rollback_fixture();
        let target = f
            .before_records
            .iter()
            .find(|r| r.updated_at == 1000)
            .unwrap()
            .id
            .clone();
        f.storage.fail_index_write.store(true, Ordering::SeqCst);
        assert!(f.svc.toggle_pin(&target).is_err());
        f.assert_unchanged("toggle_pin");
    }

    #[test]
    fn m3_rollback_delete_record_on_index_failure_keeps_blobs() {
        let f = setup_rollback_fixture();
        let target = f
            .before_records
            .iter()
            .find(|r| r.updated_at == 5000)
            .unwrap()
            .id
            .clone();
        f.storage.fail_index_write.store(true, Ordering::SeqCst);
        assert!(f.svc.delete_record(&target).is_err());
        f.assert_unchanged("delete_record");
    }

    #[test]
    fn m3_rollback_clear_unpinned_on_index_failure_keeps_records_and_blobs() {
        let f = setup_rollback_fixture();
        f.storage.fail_index_write.store(true, Ordering::SeqCst);
        assert!(f.svc.clear_unpinned().is_err());
        f.assert_unchanged("clear_unpinned");
    }

    #[test]
    fn m3_rollback_apply_settings_prune_on_index_failure() {
        let f = setup_rollback_fixture();
        let before_settings = f.svc.settings();
        let mut next = before_settings.clone();
        next.max_items = 2;
        next.dedup_update_time = false;
        f.storage.fail_index_write.store(true, Ordering::SeqCst);
        assert!(f.svc.apply_settings(f.storage.as_ref(), next).is_err());
        f.assert_unchanged("apply_settings");
        assert_eq!(
            f.svc.settings(),
            before_settings,
            "settings must stay unchanged when pruning persistence fails"
        );
    }

    #[test]
    fn m3_ingest_index_failure_leaves_no_orphan_new_text_blob() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip);

        storage.fail_index_write.store(true, Ordering::SeqCst);
        let text = format!("orphan-check-{}", "Z".repeat(5000));
        assert!(svc_ingest_result(&svc, &text, 12345).is_err());

        let txt_keys: Vec<String> = storage
            .blobs
            .lock()
            .unwrap()
            .keys()
            .filter(|(b, k)| *b == ExtBlobBucket::Data && k.starts_with("txt-"))
            .map(|(_, k)| k.clone())
            .collect();
        assert!(
            txt_keys.is_empty(),
            "failed index commit must not orphan newly written text blobs: {txt_keys:?}"
        );
    }

    fn tiny_png_local(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut cursor = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        cursor.into_inner()
    }

    fn ingest_image_result(svc: &ClipboardService, png: Vec<u8>, now_ms: i64) -> Result<bool> {
        svc.state.write().last_self_write = None;
        let dims = model::png_dimensions(&png).unwrap_or((8, 8));
        svc.ingest_outcome(
            ClipboardReadResult::Content {
                payload: ClipboardPayload::ImagePng {
                    png_bytes: png,
                    width: dims.0,
                    height: dims.1,
                },
                sequence: 0,
            },
            now_ms,
        )
    }

    #[test]
    fn m3_ingest_image_index_failure_leaves_no_orphan_image_blobs_and_restores_order() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip);

        // Commit two initial images and one unpinned text record.
        assert!(ingest_image_result(&svc, tiny_png_local(10, 10, [10, 20, 30, 255]), 100).unwrap());
        assert!(ingest_text(&svc, "middle inline text", 200));
        assert!(ingest_image_result(&svc, tiny_png_local(12, 12, [40, 50, 60, 255]), 300).unwrap());

        let img_keys_of = |storage: &MemStorage| -> Vec<String> {
            let mut keys: Vec<String> = storage
                .blobs
                .lock()
                .unwrap()
                .keys()
                .filter(|(_, k)| k.starts_with("img-") || k.starts_with("thumb-"))
                .map(|(_, k)| k.clone())
                .collect();
            keys.sort();
            keys
        };

        let before_img_keys = img_keys_of(&storage);
        assert_eq!(
            before_img_keys.len(),
            4,
            "two images + two thumbnails committed"
        );
        // Constrain max_items to 3 so the failed new image ingest would also evict index-0 image.
        svc.state.write().settings.max_items = 3;
        let before_records = records_of(&svc);
        let before_version = svc.state.read().version;

        storage.fail_index_write.store(true, Ordering::SeqCst);
        let new_png = tiny_png_local(20, 20, [200, 100, 50, 255]);
        assert!(ingest_image_result(&svc, new_png, 400).is_err());

        let after_records = records_of(&svc);
        assert_eq!(after_records.len(), before_records.len());
        assert!(
            after_records == before_records,
            "image ingest failure must restore exact pre-ingest record vector"
        );
        assert_eq!(svc.state.read().version, before_version);
        assert_eq!(
            img_keys_of(&storage),
            before_img_keys,
            "failed image ingest must clean up its own new img-*/thumb-* blobs and leave pre-existing blobs intact"
        );
    }

    #[test]
    fn m3_ingest_rollback_blob_cleanup_respects_existing_blob_references() {
        let storage = Arc::new(MemStorage::new());
        let clip = Arc::new(RecordingClipboard::new());
        let svc = activated_service(storage.clone(), clip);

        let new_text = format!("shared-prefix-new-{}", "Q".repeat(5000));
        let new_hash = compute_payload_hash(&ClipboardPayload::Text(new_text.clone()));
        let expected_key = format!("txt-{}.txt", &new_hash[..16]);

        // Existing committed record references the same BlobRef key that the new ingest will write.
        let preexisting_blob = storage
            .put_blob(ExtBlobBucket::Data, &expected_key, new_text.as_bytes())
            .unwrap();
        let existing_rec = ClipboardRecord {
            id: "existing-holder".into(),
            hash: "f".repeat(64),
            kind: ClipboardRecordKind::Text {
                text: new_text[..400].to_owned(),
                char_count: 400,
                truncated: false,
                text_blob: Some(preexisting_blob.clone()),
            },
            pinned: false,
            created_at: 10,
            updated_at: 10,
            approx_bytes: 5000,
        };
        {
            let mut st = svc.state.write();
            st.records.push(existing_rec);
            let records = st.records.clone();
            store::save_index(storage.as_ref(), &records).unwrap();
        }

        storage.fail_index_write.store(true, Ordering::SeqCst);
        assert!(svc_ingest_result(&svc, &new_text, 999).is_err());
        assert_eq!(records_of(&svc).len(), 1);
        assert!(
            storage.has_blob(ExtBlobBucket::Data, &expected_key),
            "rollback blob cleanup must not delete a blob still referenced by an existing record"
        );
    }
}
