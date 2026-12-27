//! Sandboxed persistence layer for clipboard history using `ExtensionStorage` only.

use nianova_ext_sdk::{BlobRef, ExtBlobBucket, ExtensionStorage, Result, StorageBucket};

use crate::model::{
    ClipboardRecord, ClipboardRecordKind, ClipboardSettings, EXT_CLIPBOARD_ID, HISTORY_INDEX_KEY,
    SETTING_CONFIG_KEY, THUMBNAIL_MAX_PX, make_thumbnail_png,
};

fn index_blob_ref() -> BlobRef {
    BlobRef {
        bucket: StorageBucket::Data,
        namespace: EXT_CLIPBOARD_ID.to_owned(),
        key: HISTORY_INDEX_KEY.to_owned(),
    }
}

/// Only missing settings use defaults. A failed read must not reset retention preferences.
pub fn load_settings(storage: &dyn ExtensionStorage) -> Result<ClipboardSettings> {
    let Some(value) = storage.get_setting_json(SETTING_CONFIG_KEY)? else {
        return Ok(ClipboardSettings::default());
    };
    serde_json::from_value::<ClipboardSettings>(value)
        .map(ClipboardSettings::sanitized)
        .map_err(|err| {
            nianova_ext_sdk::NianovaError::Storage(format!("invalid clipboard settings: {err}"))
        })
}

/// Saves sanitized clipboard settings to extension storage.
pub fn save_settings(storage: &dyn ExtensionStorage, settings: &ClipboardSettings) -> Result<()> {
    let clean = settings.clone().sanitized();
    let value = serde_json::to_value(clean).map_err(|err| {
        nianova_ext_sdk::NianovaError::Other(format!("serialize settings: {err}"))
    })?;
    storage.set_setting_json(SETTING_CONFIG_KEY, value)
}

/// Only a missing index is empty. Abort activation if reading existing history fails
/// so a later copy cannot overwrite it with a new, empty history.
pub fn load_index(storage: &dyn ExtensionStorage) -> Result<Vec<ClipboardRecord>> {
    let Some(bytes) = storage.get_blob(&index_blob_ref())? else {
        return Ok(Vec::new());
    };
    serde_json::from_slice(&bytes).map_err(|err| {
        nianova_ext_sdk::NianovaError::Storage(format!("invalid clipboard history index: {err}"))
    })
}

/// Persists the full clipboard history index atomically via `ExtensionStorage::put_blob`.
pub fn save_index(storage: &dyn ExtensionStorage, records: &[ClipboardRecord]) -> Result<()> {
    let bytes = serde_json::to_vec(records).map_err(|err| {
        nianova_ext_sdk::NianovaError::Other(format!("serialize clipboard history index: {err}"))
    })?;
    storage.put_blob(ExtBlobBucket::Data, HISTORY_INDEX_KEY, &bytes)?;
    Ok(())
}

/// Stores original image bytes in `Data` and a best-effort downscaled thumbnail in `Cache`.
pub fn put_image_blobs(
    storage: &dyn ExtensionStorage,
    hash_prefix16: &str,
    png_bytes: &[u8],
) -> Result<(BlobRef, Option<BlobRef>)> {
    let img_key = format!("img-{hash_prefix16}.png");
    let image_blob = storage.put_blob(ExtBlobBucket::Data, &img_key, png_bytes)?;

    let thumb_blob = if let Some(thumb_bytes) = make_thumbnail_png(png_bytes, THUMBNAIL_MAX_PX) {
        let thumb_key = format!("thumb-{hash_prefix16}.png");
        match storage.put_blob(ExtBlobBucket::Cache, &thumb_key, &thumb_bytes) {
            Ok(blob) => Some(blob),
            Err(err) => {
                tracing::warn!(key = %thumb_key, error = %err, "failed to store clipboard thumbnail");
                None
            }
        }
    } else {
        None
    };

    Ok((image_blob, thumb_blob))
}

/// Stores full text content in the `Data` bucket under a deterministic logical key.
pub fn put_text_blob(
    storage: &dyn ExtensionStorage,
    hash_prefix: &str,
    text: &str,
) -> Result<BlobRef> {
    let key = format!("txt-{hash_prefix}.txt");
    storage.put_blob(ExtBlobBucket::Data, &key, text.as_bytes())
}

/// Reads an externalized text blob back as UTF-8 text.
pub fn read_text_blob(storage: &dyn ExtensionStorage, blob: &BlobRef) -> Option<String> {
    match storage.get_blob(blob) {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(err) => {
                tracing::warn!(key = %blob.key, error = %err, "clipboard text blob is not valid UTF-8");
                None
            }
        },
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(key = %blob.key, error = %err, "failed to read clipboard text blob");
            None
        }
    }
}

/// Reads the thumbnail for an image record, falling back to the original image and best-effort
/// rebuilding the cache thumbnail if evicted.
pub fn read_preview_image(
    storage: &dyn ExtensionStorage,
    record: &ClipboardRecord,
) -> Option<Vec<u8>> {
    let ClipboardRecordKind::Image {
        image_blob,
        thumb_blob,
        ..
    } = &record.kind
    else {
        return None;
    };

    if let Some(tb) = thumb_blob
        && let Ok(Some(bytes)) = storage.get_blob(tb)
        && !bytes.is_empty()
    {
        return Some(bytes);
    }

    let original = match storage.get_blob(image_blob) {
        Ok(Some(bytes)) if !bytes.is_empty() => bytes,
        Ok(_) => return None,
        Err(err) => {
            tracing::warn!(key = %image_blob.key, error = %err, "failed to read clipboard image blob");
            return None;
        }
    };

    if let Some(thumb_bytes) = make_thumbnail_png(&original, THUMBNAIL_MAX_PX) {
        let thumb_key = thumb_blob
            .as_ref()
            .map(|b| b.key.clone())
            .unwrap_or_else(|| {
                let prefix = record.hash.get(..16).unwrap_or(record.hash.as_str());
                format!("thumb-{prefix}.png")
            });
        if let Err(err) = storage.put_blob(ExtBlobBucket::Cache, &thumb_key, &thumb_bytes) {
            tracing::debug!(key = %thumb_key, error = %err, "failed to rebuild clipboard thumbnail");
        }
        return Some(thumb_bytes);
    }

    Some(original)
}

/// Best-effort deletion of all binary blobs owned by `record`, skipping keys still referenced
/// by any entry in `remaining`.
pub fn delete_record_blobs(
    storage: &dyn ExtensionStorage,
    record: &ClipboardRecord,
    remaining: &[ClipboardRecord],
) {
    match &record.kind {
        ClipboardRecordKind::Image {
            image_blob,
            thumb_blob,
            ..
        } => {
            let image_still_used = remaining.iter().any(|r| {
                matches!(
                    &r.kind,
                    ClipboardRecordKind::Image { image_blob: other, .. } if other == image_blob
                )
            });
            if !image_still_used && let Err(err) = storage.delete_blob(image_blob) {
                tracing::debug!(key = %image_blob.key, error = %err, "failed to delete clipboard image blob");
            }

            if let Some(tb) = thumb_blob {
                let thumb_still_used = remaining.iter().any(|r| {
                    matches!(
                        &r.kind,
                        ClipboardRecordKind::Image { thumb_blob: Some(other), .. } if other == tb
                    )
                });
                if !thumb_still_used && let Err(err) = storage.delete_blob(tb) {
                    tracing::debug!(key = %tb.key, error = %err, "failed to delete clipboard thumbnail blob");
                }
            }
        }
        ClipboardRecordKind::Text {
            text_blob: Some(tb),
            ..
        } => {
            let text_still_used = remaining.iter().any(|r| {
                matches!(
                    &r.kind,
                    ClipboardRecordKind::Text { text_blob: Some(other), .. } if other == tb
                )
            });
            if !text_still_used && let Err(err) = storage.delete_blob(tb) {
                tracing::debug!(key = %tb.key, error = %err, "failed to delete clipboard text blob");
            }
        }
        _ => {}
    }
}
