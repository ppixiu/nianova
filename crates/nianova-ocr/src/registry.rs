//! Static metadata for downloadable OCR models and the shared ONNX Runtime.

use std::path::{Path, PathBuf};

use nianova_ext_sdk::{OCR_ENGINE_PPOCR_V6_SMALL, OCR_ENGINE_PPOCR_V6_TINY};

/// Required relative file paths inside an installed local model directory.
pub const REQUIRED_MODEL_FILES: [&str; 4] = [
    "det/inference.onnx",
    "det/inference.yml",
    "rec/inference.onnx",
    "rec/inference.yml",
];

/// Shared ONNX Runtime version bundled from Microsoft's official release.
pub const RUNTIME_VERSION: &str = "1.24.4";

/// One downloadable file with official mirror URLs and exact integrity metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArtifactSpec {
    pub relative_path: &'static str,
    pub urls: &'static [&'static str],
    pub expected_size: u64,
    pub sha256: &'static str,
}

/// Metadata describing the shared ONNX Runtime redistributable archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeSpec {
    pub version: &'static str,
    /// Expected total download volume for the runtime archive.
    pub estimated_bytes: u64,
    pub urls: &'static [&'static str],
    pub expected_size: u64,
    pub sha256: &'static str,
}

impl RuntimeSpec {
    /// Returns the archive artifact metadata for streaming download.
    pub fn archive_spec(&self) -> ArtifactSpec {
        ArtifactSpec {
            relative_path: "onnxruntime.zip",
            urls: self.urls,
            expected_size: self.expected_size,
            sha256: self.sha256,
        }
    }

    /// Returns `onnxruntime/<version>` relative to the runtime storage root.
    pub fn relative_dir(&self) -> PathBuf {
        PathBuf::from("onnxruntime").join(self.version)
    }

    /// Resolves the concrete version directory under `runtime_root`.
    pub fn runtime_dir(&self, runtime_root: &Path) -> PathBuf {
        runtime_root.join("onnxruntime").join(self.version)
    }
}

/// Static metadata describing a downloadable local OCR model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    /// Download size of the model files themselves (excludes shared runtime).
    pub estimated_bytes: u64,
    pub files: &'static [ArtifactSpec],
}

impl ModelSpec {
    /// Sum of model artifact sizes in bytes.
    pub fn model_bytes(&self) -> u64 {
        self.estimated_bytes
    }

    /// Effective relative paths required on disk for this model.
    pub fn required_paths(&self) -> Vec<&str> {
        if self.files.is_empty() {
            REQUIRED_MODEL_FILES.to_vec()
        } else {
            self.files.iter().map(|file| file.relative_path).collect()
        }
    }
}

/// Official shared ONNX Runtime 1.24.4 for Windows x64 (Microsoft GitHub Releases).
pub const RUNTIME_SPEC: RuntimeSpec = RuntimeSpec {
    version: RUNTIME_VERSION,
    estimated_bytes: 74_442_783,
    urls: &[
        "https://github.com/microsoft/onnxruntime/releases/download/v1.24.4/onnxruntime-win-x64-1.24.4.zip",
    ],
    expected_size: 74_442_783,
    sha256: "d2319fddfb6ea4db99ccc4b60c85c517bcd855721f5daa6a06d40d7cb2ee2357",
};

/// Built-in local model registry with ModelScope primary and pinned Hugging Face fallback URLs.
pub const MODEL_SPECS: [ModelSpec; 2] = [
    ModelSpec {
        id: OCR_ENGINE_PPOCR_V6_TINY,
        display_name: "PaddleOCR PP-OCRv6 Tiny",
        description: "轻量级本地 OCR 模型，体积小、速度快，适合常规中英文截图识别（49 种语言）",
        estimated_bytes: 6_299_683,
        files: &[
            ArtifactSpec {
                relative_path: "det/inference.onnx",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_tiny_det_onnx/resolve/master/inference.onnx",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_det_onnx/resolve/2ba1506c0380b8f0b03dd142459aac66d4421f6c/inference.onnx",
                ],
                expected_size: 1_780_590,
                sha256: "193bab7a04fca699a6c82e6abb5b81bdb28177f0abd4062552b04908dafb19f8",
            },
            ArtifactSpec {
                relative_path: "det/inference.yml",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_tiny_det_onnx/resolve/master/inference.yml",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_det_onnx/resolve/2ba1506c0380b8f0b03dd142459aac66d4421f6c/inference.yml",
                ],
                expected_size: 883,
                sha256: "3ac018be6f97499a08faa3bbdeb33640968d9307f6736d152902747a9f259593",
            },
            ArtifactSpec {
                relative_path: "rec/inference.onnx",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/master/inference.onnx",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/2612ab37152ae0a677521bae4e1e3d4fb4cf7c30/inference.onnx",
                ],
                expected_size: 4_462_639,
                sha256: "9ef676d6ed3c88256a2d92c640c44f25b0c40947e111b14b8be8f594091563e6",
            },
            ArtifactSpec {
                relative_path: "rec/inference.yml",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/master/inference.yml",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_tiny_rec_onnx/resolve/2612ab37152ae0a677521bae4e1e3d4fb4cf7c30/inference.yml",
                ],
                expected_size: 55_571,
                sha256: "66170210bad538e83fff3c4a3867e547d6bf20b50d64b20347c4b913f3034ea1",
            },
        ],
    },
    ModelSpec {
        id: OCR_ENGINE_PPOCR_V6_SMALL,
        display_name: "PaddleOCR PP-OCRv6 Small",
        description: "更高精度的本地 OCR 模型，适合复杂排版与小字号文字识别（50 种语言）",
        estimated_bytes: 31_191_354,
        files: &[
            ArtifactSpec {
                relative_path: "det/inference.onnx",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/master/inference.onnx",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/28fe5895c24fd108c19eb3e8479f4ab385fbfc62/inference.onnx",
                ],
                expected_size: 9_880_512,
                sha256: "d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e",
            },
            ArtifactSpec {
                relative_path: "det/inference.yml",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/master/inference.yml",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/resolve/28fe5895c24fd108c19eb3e8479f4ab385fbfc62/inference.yml",
                ],
                expected_size: 885,
                sha256: "193f435274bf9f0b5f71a929bbfbcf148282df7e633b34e7c373e8f44741b516",
            },
            ArtifactSpec {
                relative_path: "rec/inference.onnx",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/master/inference.onnx",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/b8f84f0b80c529de40b4fbb3544b84fa7233a513/inference.onnx",
                ],
                expected_size: 21_159_378,
                sha256: "5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634",
            },
            ArtifactSpec {
                relative_path: "rec/inference.yml",
                urls: &[
                    "https://modelscope.cn/models/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/master/inference.yml",
                    "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/resolve/b8f84f0b80c529de40b4fbb3544b84fa7233a513/inference.yml",
                ],
                expected_size: 150_579,
                sha256: "ab078671bb49f06228eadccd34f1bb501e157f7a047095ffb943ba81512c77d1",
            },
        ],
    },
];

/// Returns all built-in local OCR model specs.
pub fn builtin_model_specs() -> &'static [ModelSpec] {
    &MODEL_SPECS
}

/// Finds a built-in local model spec by engine id.
pub fn find_model_spec(id: &str) -> Option<&'static ModelSpec> {
    MODEL_SPECS.iter().find(|spec| spec.id == id)
}
