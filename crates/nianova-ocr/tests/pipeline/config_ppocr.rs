//! Tests for official PP-OCRv6 `inference.yml` parsing (including `Hpi:` YAML anchors).

use nianova_ocr::{
    DetConfig, ModelSpec, RecConfig, find_model_spec, parse_det_config, parse_rec_config,
};
use sha2::{Digest, Sha256};

const OFFICIAL_DET_YML: &str = include_str!("../fixtures/ppocrv6_tiny_det_inference.yml");
const OFFICIAL_REC_YML: &str = include_str!("../fixtures/ppocrv6_tiny_rec_inference.yml");

fn assert_fixture_sha256(yml: &str, expected_hex: &str) {
    let canonical = yml.replace("\r\n", "\n");
    let digest = Sha256::digest(canonical.as_bytes());
    let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        actual, expected_hex,
        "fixture must be byte-exact official file"
    );
}

fn tiny_spec() -> &'static ModelSpec {
    find_model_spec("ppocr-v6-tiny").unwrap()
}

#[test]
fn official_det_fixture_parses_with_hpi_anchors() {
    assert_fixture_sha256(OFFICIAL_DET_YML, tiny_spec().files[1].sha256);
    assert!(OFFICIAL_DET_YML.contains("Hpi:"));
    assert!(OFFICIAL_DET_YML.contains("&id001"));
    assert!(OFFICIAL_DET_YML.contains("*id001"));

    let lf = OFFICIAL_DET_YML.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    let cfg = parse_det_config(&lf).unwrap();
    assert_eq!(parse_det_config(&crlf).unwrap(), cfg);
    assert_eq!(cfg.thresh, 0.2);
    assert_eq!(cfg.box_thresh, 0.4);
    assert_eq!(cfg.unclip_ratio, 1.4);
    assert_eq!(cfg.max_candidates, 3000);
    assert_eq!(cfg.mean, [0.485, 0.456, 0.406]);
    assert_eq!(cfg.std, [0.229, 0.224, 0.225]);
}

#[test]
fn det_config_extracts_custom_values_flow_and_block_lists() {
    let yaml = r#"
Global:
  model_name: PP-OCRv6_tiny_det
Hpi:
  backend_configs:
    paddle_infer:
      trt_dynamic_shapes: &id001
        x:
        - [1, 3, 32, 32]
    tensorrt:
      dynamic_shapes: *id001
PreProcess:
  transform_ops:
  - DecodeImage:
      channels: 3
  - NormalizeImage:
      mean: [0.5, 0.25, 0.125]
      order: hwc
      std:
      - 0.11
      - 0.22 # inline comment after value
      - 0.33
  - ToCHWImage: null
PostProcess:
  name: DBPostProcess
  thresh: 0.31
  box_thresh: 0.62
  unclip_ratio: 2.25
  max_candidates: 888
"#;
    let cfg = parse_det_config(yaml).unwrap();
    assert_eq!(cfg.thresh, 0.31);
    assert_eq!(cfg.box_thresh, 0.62);
    assert_eq!(cfg.unclip_ratio, 2.25);
    assert_eq!(cfg.max_candidates, 888);
    assert_eq!(cfg.mean, [0.5, 0.25, 0.125]);
    assert_eq!(cfg.std, [0.11, 0.22, 0.33]);
}

#[test]
fn det_config_defaults_for_missing_or_invalid_fields() {
    assert_eq!(parse_det_config("").unwrap(), DetConfig::default());
    assert_eq!(
        parse_det_config("Global:\n  model_name: foo\n").unwrap(),
        DetConfig::default()
    );

    // Only one field provided: rest fall back to defaults.
    let partial = parse_det_config("PostProcess:\n  thresh: 0.45\n").unwrap();
    assert_eq!(partial.thresh, 0.45);
    assert_eq!(partial.box_thresh, DetConfig::default().box_thresh);
    assert_eq!(partial.unclip_ratio, DetConfig::default().unclip_ratio);
    assert_eq!(partial.max_candidates, DetConfig::default().max_candidates);

    // Non-positive / non-finite / non-numeric values fall back to defaults.
    let invalid = parse_det_config(
        r#"
PostProcess:
  thresh: 0
  box_thresh: -0.5
  unclip_ratio: abc
  max_candidates: 0
PreProcess:
  transform_ops:
  - NormalizeImage:
      mean: [0.1, 0.2]
      std: [not-a-number, 0.2, 0.3]
"#,
    )
    .unwrap();
    assert_eq!(invalid, DetConfig::default());

    // max_candidates wrong type (float string) also keeps default.
    let max_float = parse_det_config("PostProcess:\n  max_candidates: 12.5\n").unwrap();
    assert_eq!(
        max_float.max_candidates,
        DetConfig::default().max_candidates
    );
}

#[test]
fn official_rec_fixture_parses_full_dict_with_special_characters() {
    assert_fixture_sha256(OFFICIAL_REC_YML, tiny_spec().files[3].sha256);
    assert!(OFFICIAL_REC_YML.contains("Hpi:"));
    assert!(OFFICIAL_REC_YML.contains("&id001"));
    assert!(OFFICIAL_REC_YML.contains("*id001"));

    let lf = OFFICIAL_REC_YML.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    let cfg = parse_rec_config(&lf).unwrap();
    assert_eq!(parse_rec_config(&crlf).unwrap(), cfg);
    assert_eq!(cfg.image_shape, [3, 48, 320]);
    assert_eq!(cfg.character_dict.len(), 6904);
    assert!(cfg.character_dict.iter().all(|c| !c.is_empty()));

    let dict = &cfg.character_dict;
    assert_eq!(dict[0], "!");
    assert_eq!(dict[1], "\""); // YAML '"'
    assert_eq!(dict[6], "'"); // YAML ''''
    assert_eq!(dict[12], "-"); // YAML '-'
    assert_eq!(dict[23], "\\"); // YAML bare backslash `- \`
    assert_eq!(dict[616], "\u{3000}"); // U+3000 full-width space
    assert!(dict.contains(&"中".to_owned()));
    assert!(dict.contains(&"ａ".to_owned()));
}

#[test]
fn rec_config_handles_quotes_backslashes_unicode_and_flow_lists() {
    let yaml = r#"
PreProcess:
  transform_ops:
  - RecResizeImg:
      image_shape: [3, 48, 640]
PostProcess:
  name: CTCLabelDecode
  character_dict:
  - ''''
  - '-'
  - \
  - 　
  - "\u3000"
  - "\""
  - "\\"
  - "\u4F60"
  - "\x41"
  - 中
"#;
    let cfg = parse_rec_config(yaml).unwrap();
    assert_eq!(cfg.image_shape, [3, 48, 640]);
    assert_eq!(
        cfg.character_dict,
        vec![
            "'", "-", "\\", "\u{3000}", "\u{3000}", "\"", "\\", "你", "A", "中",
        ]
    );

    let flow = parse_rec_config(
        "PreProcess:\n  transform_ops:\n  - RecResizeImg:\n      image_shape: [3, 32, 480]\nPostProcess:\n  character_dict: ['a', '''', \"\\\"\", \"\\\\\", \"-\"]\n",
    )
    .unwrap();
    assert_eq!(flow.image_shape, [3, 32, 480]);
    assert_eq!(flow.character_dict, vec!["a", "'", "\"", "\\", "-"]);
}

#[test]
fn rec_config_defaults_for_missing_or_invalid_fields() {
    assert_eq!(parse_rec_config("").unwrap(), RecConfig::default());

    // Invalid image_shape (zero dimension) keeps default; absent dict keeps empty vec.
    let bad_shape = parse_rec_config(
        "PreProcess:\n  transform_ops:\n  - RecResizeImg:\n      image_shape: [3, 0, 320]\n",
    )
    .unwrap();
    assert_eq!(bad_shape.image_shape, [3, 48, 320]);
    assert!(bad_shape.character_dict.is_empty());

    // Without RecResizeImg, character_dict is still extracted.
    let dict_only = parse_rec_config("PostProcess:\n  character_dict:\n  - a\n  - b\n").unwrap();
    assert_eq!(dict_only.image_shape, [3, 48, 320]);
    assert_eq!(dict_only.character_dict, vec!["a", "b"]);
}
