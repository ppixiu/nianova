//! UI-free multi-engine OCR coordinator: system WinRT OCR plus downloadable official
//! PP-OCRv6 Tiny/Small models, shared ONNX Runtime 1.24.4 (`load-dynamic`), and a
//! single-session lazy loader with a 120s idle recycle policy.

mod config;
mod downloader;
mod manager;
mod ppocr;
mod registry;

pub use config::{DetConfig, RecConfig, parse_det_config, parse_rec_config};
pub use downloader::{
    CancelSignal, DownloadError, DownloadResult, build_http_client, commit_staging_dir,
    download_artifact_with_fallback, extract_runtime_zip, hex_encode, is_allowed_download_host,
    is_model_installed, is_runtime_ready, run_model_download_job, run_model_download_job_blocking,
    runtime_dll_path, runtime_install_dir, sha256_file, validate_download_url,
    verify_runtime_integrity,
};
pub use manager::{DEFAULT_IDLE_TTL, OcrManager, OcrStorageDirs};
pub use ppocr::{
    DET_ALIGN_MULTIPLE, DET_MAX_SIDE, MIN_REC_CONFIDENCE, PpOcrSession, REC_INPUT_HEIGHT,
    REC_MAX_WIDTH, REC_MIN_WIDTH, ctc_greedy_decode, init_ort_runtime, ort_runtime_initialized,
    postprocess_dbnet_heatmap,
};
pub use registry::{
    ArtifactSpec, MODEL_SPECS, ModelSpec, REQUIRED_MODEL_FILES, RUNTIME_SPEC, RUNTIME_VERSION,
    RuntimeSpec, builtin_model_specs, find_model_spec,
};
