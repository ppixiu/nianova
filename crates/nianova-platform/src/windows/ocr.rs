//! Windows OCR implementation backed by WinRT `Windows.Media.Ocr.OcrEngine`.

use std::sync::OnceLock;
use std::time::Instant;

use nianova_ext_sdk::{
    NianovaError, OCR_ENGINE_SYSTEM, OCR_LANGUAGE_AUTO, OcrImage, OcrLanguageInfo, OcrLine,
    OcrRect, OcrResult, OcrWord, Result,
};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::core::HSTRING;
use windows_sys::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows_sys::Win32::System::Com::{
    CO_MTA_USAGE_COOKIE, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoIncrementMTAUsage,
    CoInitializeEx, CoUninitialize,
};

use crate::ocr::{clean_winrt_line_words, preprocess_ocr_image, validate_ocr_image};

/// Pins a process-lifetime MTA reference so unloading per-thread COM apartments can never drop
/// the MTA refcount to zero (which would invalidate WinRT `FactoryCache` factory pointers).
fn ensure_process_mta_alive() -> Result<()> {
    // Store the opaque cookie as usize to satisfy Sync; the cookie is intentionally kept forever
    // and `CoDecrementMTAUsage` is never called.
    static MTA_USAGE_COOKIE: OnceLock<std::result::Result<usize, i32>> = OnceLock::new();
    let status = MTA_USAGE_COOKIE.get_or_init(|| {
        let mut cookie: CO_MTA_USAGE_COOKIE = std::ptr::null_mut();
        // SAFETY: `cookie` is a valid writable out-pointer; API is safe on MTA, STA, or uninitialized threads.
        let hr = unsafe { CoIncrementMTAUsage(&mut cookie) };
        if hr == S_OK || hr == S_FALSE {
            Ok(cookie as usize)
        } else {
            Err(hr)
        }
    });
    match status {
        Ok(_) => Ok(()),
        Err(hr) => Err(NianovaError::Platform(format!(
            "无法保持进程级 COM MTA 存活（HRESULT {hr:#x}）"
        ))),
    }
}

struct ComInitGuard {
    uninit: bool,
}

impl ComInitGuard {
    fn init_mta() -> Result<Self> {
        ensure_process_mta_alive()?;
        // SAFETY: reserved parameter must be null; called on the current thread which must
        // balance `CoUninitialize` on Drop when this call succeeded.
        let hr = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_MULTITHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self { uninit: true })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread is already initialized as STA (e.g. host UI thread); WinRT OCR types are
            // agile so we can proceed without re-initializing or unbalancing COM.
            Ok(Self { uninit: false })
        } else {
            Err(NianovaError::Platform(format!(
                "初始化 OCR 线程 COM 环境失败（HRESULT {hr:#x}）"
            )))
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.uninit {
            // SAFETY: balanced with the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn ocr_err(context: &str, err: windows::core::Error) -> NianovaError {
    NianovaError::Platform(format!("{context}：{err}"))
}

/// Filters installed OCR languages down to Chinese (`zh*`) and English (`en*`) packs,
/// with Chinese first and English second (preserving relative order within each family).
/// Falls back to the original list when no `zh*` or `en*` pack is installed so system OCR
/// is not misreported as unavailable on non-zh/en systems.
pub fn filter_zh_en_languages(installed: Vec<OcrLanguageInfo>) -> Vec<OcrLanguageInfo> {
    let mut zh = Vec::new();
    let mut en = Vec::new();
    for lang in &installed {
        let Some(prefix) = lang.tag.get(..2) else {
            continue;
        };
        if prefix.eq_ignore_ascii_case("zh") {
            zh.push(lang.clone());
        } else if prefix.eq_ignore_ascii_case("en") {
            en.push(lang.clone());
        }
    }
    if zh.is_empty() && en.is_empty() {
        return installed;
    }
    zh.extend(en);
    zh
}

pub fn available_languages() -> Vec<OcrLanguageInfo> {
    let Ok(_com) = ComInitGuard::init_mta() else {
        return Vec::new();
    };
    let Ok(languages) = OcrEngine::AvailableRecognizerLanguages() else {
        return Vec::new();
    };
    let Ok(count) = languages.Size() else {
        return Vec::new();
    };

    let mut installed = Vec::with_capacity(count as usize);
    for index in 0..count {
        let Ok(lang) = languages.GetAt(index) else {
            continue;
        };
        let Ok(tag) = lang.LanguageTag().map(|tag| tag.to_string()) else {
            continue;
        };
        if tag.trim().is_empty() {
            continue;
        }
        let display_name = lang
            .DisplayName()
            .map(|name| name.to_string())
            .ok()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| tag.clone());
        installed.push(OcrLanguageInfo { tag, display_name });
    }

    if installed.is_empty() {
        return Vec::new();
    }
    let mut result = Vec::with_capacity(installed.len() + 1);
    result.push(OcrLanguageInfo {
        tag: OCR_LANGUAGE_AUTO.to_owned(),
        display_name: "自动（跟随系统）".into(),
    });
    result.extend(filter_zh_en_languages(installed));
    result
}

fn create_engine(language: Option<&str>) -> Result<OcrEngine> {
    let tag = language.map(str::trim).unwrap_or("");
    if tag.is_empty() || tag.eq_ignore_ascii_case(OCR_LANGUAGE_AUTO) {
        let first_err = match OcrEngine::TryCreateFromUserProfileLanguages() {
            Ok(engine) => return Ok(engine),
            Err(err) => err,
        };
        // Fallback: user profile languages may lack a matching OCR pack (e.g. display language vs
        // installed OCR language pack). Try each installed, supported recognizer language in order.
        if let Ok(languages) = OcrEngine::AvailableRecognizerLanguages()
            && let Ok(count) = languages.Size()
        {
            for index in 0..count {
                let Ok(lang) = languages.GetAt(index) else {
                    continue;
                };
                if !OcrEngine::IsLanguageSupported(&lang).unwrap_or(false) {
                    continue;
                }
                if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                    return Ok(engine);
                }
            }
        }
        return Err(NianovaError::Platform(format!(
            "系统默认 OCR 引擎不可用，请确认 Windows 已安装对应的 OCR 语言包或切换本地 OCR 模型（{first_err}）"
        )));
    }

    let lang = Language::CreateLanguage(&HSTRING::from(tag)).map_err(|err| {
        NianovaError::InvalidInput(format!("无效的 OCR 语言标签「{tag}」：{err}"))
    })?;
    let supported = OcrEngine::IsLanguageSupported(&lang).unwrap_or(false);
    let engine = if supported {
        OcrEngine::TryCreateFromLanguage(&lang).ok()
    } else {
        None
    };
    engine.ok_or_else(|| {
        NianovaError::Platform(format!(
            "未安装语言「{tag}」的 Windows OCR 语言包，请在 Windows 设置中安装该语言包或切换本地 OCR 模型"
        ))
    })
}

fn rgba_to_premultiplied_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(rgba.len());
    let (pixels, _rem) = rgba.as_chunks::<4>();
    for px in pixels {
        let alpha = u32::from(px[3]);
        let r = (u32::from(px[0]) * alpha + 127) / 255;
        let g = (u32::from(px[1]) * alpha + 127) / 255;
        let b = (u32::from(px[2]) * alpha + 127) / 255;
        bgra.push(b as u8);
        bgra.push(g as u8);
        bgra.push(r as u8);
        bgra.push(px[3]);
    }
    bgra
}

pub fn recognize(image: &OcrImage, language: Option<&str>) -> Result<OcrResult> {
    validate_ocr_image(image)?;
    let _com = ComInitGuard::init_mta()?;
    let started = Instant::now();

    let engine = create_engine(language)?;
    let max_dimension = OcrEngine::MaxImageDimension()
        .map_err(|err| ocr_err("无法读取 Windows OCR 最大图像尺寸", err))?;
    let prepared = preprocess_ocr_image(image, max_dimension)?;

    let bgra = rgba_to_premultiplied_bgra(&prepared.rgba);
    let writer = DataWriter::new().map_err(|err| ocr_err("无法创建图像缓冲区写入器", err))?;
    writer
        .WriteBytes(&bgra)
        .map_err(|err| ocr_err("写入 OCR 图像像素失败", err))?;
    let buffer = writer
        .DetachBuffer()
        .map_err(|err| ocr_err("读取 OCR 图像缓冲区失败", err))?;
    drop(writer);

    let width = i32::try_from(prepared.width)
        .map_err(|_| NianovaError::InvalidInput("OCR image width out of range".into()))?;
    let height = i32::try_from(prepared.height)
        .map_err(|_| NianovaError::InvalidInput("OCR image height out of range".into()))?;
    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        width,
        height,
        BitmapAlphaMode::Premultiplied,
    )
    .map_err(|err| ocr_err("无法构造 OCR 软件位图", err))?;

    let win_result = engine
        .RecognizeAsync(&bitmap)
        .map_err(|err| ocr_err("启动系统 OCR 识别失败", err))?
        .join()
        .map_err(|err| ocr_err("系统 OCR 识别失败", err))?;

    let win_lines = win_result
        .Lines()
        .map_err(|err| ocr_err("读取 OCR 识别行失败", err))?;
    let line_count = win_lines
        .Size()
        .map_err(|err| ocr_err("读取 OCR 行数失败", err))?;

    let mut lines = Vec::with_capacity(line_count as usize);
    let mut line_texts = Vec::with_capacity(line_count as usize);
    for index in 0..line_count {
        let line = win_lines
            .GetAt(index)
            .map_err(|err| ocr_err("读取 OCR 行失败", err))?;
        let words_view = line
            .Words()
            .map_err(|err| ocr_err("读取 OCR 行单词失败", err))?;
        let word_count = words_view
            .Size()
            .map_err(|err| ocr_err("读取 OCR 单词数失败", err))?;

        let mut words = Vec::with_capacity(word_count as usize);
        let mut word_texts: Vec<String> = Vec::with_capacity(word_count as usize);
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = 0.0_f32;
        let mut max_y = 0.0_f32;
        for w_idx in 0..word_count {
            let word = words_view
                .GetAt(w_idx)
                .map_err(|err| ocr_err("读取 OCR 单词失败", err))?;
            let word_text = word
                .Text()
                .map_err(|err| ocr_err("读取 OCR 单词文本失败", err))?
                .to_string();
            let raw = word
                .BoundingRect()
                .map_err(|err| ocr_err("读取 OCR 单词位置失败", err))?;
            let bounds = prepared.map_rect_to_source(OcrRect {
                x: raw.X,
                y: raw.Y,
                width: raw.Width,
                height: raw.Height,
            });
            min_x = min_x.min(bounds.x);
            min_y = min_y.min(bounds.y);
            max_x = max_x.max(bounds.x + bounds.width);
            max_y = max_y.max(bounds.y + bounds.height);
            word_texts.push(word_text.clone());
            words.push(OcrWord {
                text: word_text,
                bounds,
            });
        }

        let line_text = if word_texts.is_empty() {
            line.Text().map(|t| t.to_string()).unwrap_or_default()
        } else {
            let refs: Vec<&str> = word_texts.iter().map(String::as_str).collect();
            clean_winrt_line_words(&refs)
        };
        let bounds = if words.is_empty() {
            OcrRect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            }
        } else {
            OcrRect {
                x: min_x,
                y: min_y,
                width: (max_x - min_x).max(0.0),
                height: (max_y - min_y).max(0.0),
            }
        };
        line_texts.push(line_text.clone());
        lines.push(OcrLine {
            text: line_text,
            bounds,
            words,
        });
    }

    let detected_language = engine
        .RecognizerLanguage()
        .ok()
        .and_then(|lang| lang.LanguageTag().ok())
        .map(|tag| tag.to_string());
    let language_out = detected_language.or_else(|| {
        language
            .map(str::trim)
            .filter(|tag| !tag.is_empty() && !tag.eq_ignore_ascii_case(OCR_LANGUAGE_AUTO))
            .map(str::to_owned)
    });

    Ok(OcrResult {
        engine_id: OCR_ENGINE_SYSTEM.to_owned(),
        language: language_out,
        text: line_texts.join("\n"),
        lines,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}
