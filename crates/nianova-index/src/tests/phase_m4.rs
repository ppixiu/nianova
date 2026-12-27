//! Phase M4 tests: snapshot v4 protocol, streaming guards, tombstone compaction,
//! USN sparse `created_ts` round-trips, and dirty/persist semantics.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, BufWriter, Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use nianova_ext_sdk::{FileCategory, NianovaError};
use tempfile::TempDir;

use crate::exclusion::{ExclusionConfig, ExclusionMatcher, ExclusionRule, ExclusionRuleKind};
use crate::snapshot::{
    MAX_SNAPSHOT_BYTES, SNAPSHOT_MAGIC, SNAPSHOT_VERSION, SnapshotLoadStatus, V4HeaderInfo,
    category_to_u8, exclusion_config_hash, normalize_root_set, read_snapshot_stream,
    write_snapshot_stream, write_v4_header,
};
use crate::{FallbackIndexEngine, HybridIndexEngine, IndexStore, NO_PARENT, SearchEngine};

fn cfg_default() -> ExclusionConfig {
    ExclusionConfig {
        rules: Vec::new(),
        exclude_hidden: false,
        exclude_system: false,
        max_file_size_bytes: None,
    }
}

fn make_app(path: &str, name: &str) -> nianova_ext_sdk::FileEntry {
    nianova_ext_sdk::FileEntry {
        id: 0,
        name: name.into(),
        path: path.into(),
        parent_dir: r"D:\Apps".into(),
        extension: "exe".into(),
        category: FileCategory::App,
        size_bytes: 512,
        modified_ts: 1_700_000_000,
        is_dir: false,
        is_hidden: false,
        is_system: false,
    }
}

fn sentinel_store() -> IndexStore {
    let mut s = IndexStore::new();
    let d = s.insert_dir(NO_PARENT, "sentinel_dir", false, false);
    s.insert_file(
        d,
        "sentinel_keep.md",
        "md",
        FileCategory::Document,
        777,
        1_700_000_000,
        false,
        false,
    );
    s
}

fn assert_sentinel_untouched(s: &IndexStore, before_est: usize) {
    assert_eq!(s.file_count(), 1, "sentinel file_count mutated");
    assert_eq!(s.dir_count(), 1, "sentinel dir_count mutated");
    assert_eq!(s.size_bytes(0), 777, "sentinel meta mutated");
    assert!(
        s.files()
            .iter()
            .any(|f| s.pool_str(f.name_off, f.name_len) == "sentinel_keep.md"),
        "sentinel entry missing after failed load"
    );
    assert_eq!(
        s.estimated_bytes(),
        before_est,
        "IndexStore backing buffers changed on failed load"
    );
}

fn encode_store_v4(
    store: &IndexStore,
    roots: &[PathBuf],
    cfg: &ExclusionConfig,
    vol_keys: &[String],
) -> Vec<u8> {
    let mut out = Vec::new();
    let wrote = write_snapshot_stream(
        &mut out,
        store,
        1_700_000_123,
        roots,
        exclusion_config_hash(cfg),
        vol_keys,
    )
    .unwrap();
    assert!(wrote, "small fixture snapshot must fit");
    out
}

struct HeaderOffsets {
    roots_count: usize,
    first_root_len: usize,
    has_meta: usize,
    pool_len: usize,
    dir_count: usize,
    file_count: usize,
    body: usize,
}

fn read_u32_at(bytes: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap())
}

fn offsets_of(bytes: &[u8]) -> HeaderOffsets {
    assert_eq!(&bytes[0..8], SNAPSHOT_MAGIC);
    assert_eq!(read_u32_at(bytes, 8), SNAPSHOT_VERSION);
    let mut p = 28usize;
    let roots_count = p;
    let rc = read_u32_at(bytes, p) as usize;
    p += 4;
    assert!(rc >= 1);
    let first_root_len = p;
    for _ in 0..rc {
        let l = read_u32_at(bytes, p) as usize;
        p += 4 + l;
    }
    let vc = read_u32_at(bytes, p) as usize;
    p += 4;
    for _ in 0..vc {
        let l = read_u32_at(bytes, p) as usize;
        p += 4 + l;
    }
    let ec = read_u32_at(bytes, p) as usize;
    p += 4;
    for _ in 0..ec {
        let l = read_u32_at(bytes, p) as usize;
        p += 4 + l;
    }
    p += 8; // next_id
    let has_meta = p;
    p += 1;
    let pool_len = p;
    p += 4;
    let dir_count = p;
    p += 4;
    let file_count = p;
    p += 4;
    HeaderOffsets {
        roots_count,
        first_root_len,
        has_meta,
        pool_len,
        dir_count,
        file_count,
        body: p,
    }
}

#[test]
fn m4_v3_snapshot_invalid_and_preserves_current_store() {
    // v3 magic + little-endian version 3 + realistic postcard payload bytes.
    let mut v3 = Vec::new();
    v3.extend_from_slice(SNAPSHOT_MAGIC);
    v3.extend_from_slice(&3u32.to_le_bytes());
    v3.extend_from_slice(
        &postcard::to_allocvec(&("NianovaV3Payload", 123u64, vec![1u8, 2, 3])).unwrap(),
    );

    let root = PathBuf::from(r"D:\m4_v3_root");
    let cfg = cfg_default();
    let mut store = sentinel_store();
    let est = store.estimated_bytes();
    let status = read_snapshot_stream(
        v3.as_slice(),
        &mut store,
        std::slice::from_ref(&root),
        &cfg,
        &[],
    );
    assert_eq!(status, SnapshotLoadStatus::InvalidOrCorrupt);
    assert_sentinel_untouched(&store, est);

    let engine = FallbackIndexEngine::new(cfg).unwrap();
    engine.set_apps(vec![make_app(
        r"D:\Apps\SentinelApp.exe",
        "SentinelApp.exe",
    )]);
    let est2 = engine.with_store(|s| s.estimated_bytes());
    let st = engine
        .load_snapshot_reader(Cursor::new(v3), &[root])
        .unwrap();
    assert_eq!(st, SnapshotLoadStatus::InvalidOrCorrupt);
    assert!(engine.with_store(|s| s.estimated_bytes() == est2 && s.apps().len() == 1));
    engine.stop();
}

#[test]
fn m4_mismatched_config_early_return_even_with_broken_body() {
    let root = PathBuf::from(r"D:\m4_cfg_root");
    let cfg = cfg_default();
    let mut base_store = IndexStore::new();
    let d = base_store.insert_dir(NO_PARENT, r"D:\m4_cfg_root", false, false);
    base_store.insert_file(
        d,
        "keep.txt",
        "txt",
        FileCategory::Document,
        10,
        100,
        false,
        false,
    );
    let vol = vec!["vol-a".to_string()];
    let valid = encode_store_v4(&base_store, std::slice::from_ref(&root), &cfg, &vol);
    let off = offsets_of(&valid);

    // 1) exclusion_hash mismatch with valid prefix + deliberately broken body.
    let mut wrong_hash = valid[..off.body].to_vec();
    wrong_hash.extend_from_slice(&[0xFF, 0xEE, 0xDD]);
    let wrong_excl = exclusion_config_hash(&ExclusionConfig {
        exclude_hidden: !cfg.exclude_hidden,
        ..cfg.clone()
    });
    wrong_hash[20..28].copy_from_slice(&wrong_excl.to_le_bytes());
    let mut target = sentinel_store();
    let est = target.estimated_bytes();
    assert_eq!(
        read_snapshot_stream(
            wrong_hash.as_slice(),
            &mut target,
            std::slice::from_ref(&root),
            &cfg,
            &vol
        ),
        SnapshotLoadStatus::MismatchedConfig
    );
    assert_sentinel_untouched(&target, est);

    // 2) roots mismatch + corrupt short body -> MismatchedConfig.
    let other_roots = normalize_root_set(&[PathBuf::from(r"D:\other_m4_root")]);
    let mut wrong_roots = Vec::new();
    write_v4_header(
        &mut wrong_roots,
        &V4HeaderInfo {
            saved_at_ts: 1,
            exclusion_hash: exclusion_config_hash(&cfg),
            roots: &other_roots,
            volume_keys: &vol,
            explicit_root_keys: &[],
            next_id: 1,
            has_meta: false,
            pool_len: 999,
            dir_count: 999,
            file_count: 999,
        },
    )
    .unwrap();
    wrong_roots.extend_from_slice(&[0u8; 5]);
    let mut target2 = sentinel_store();
    let est2 = target2.estimated_bytes();
    assert_eq!(
        read_snapshot_stream(
            wrong_roots.as_slice(),
            &mut target2,
            std::slice::from_ref(&root),
            &cfg,
            &vol
        ),
        SnapshotLoadStatus::MismatchedConfig
    );
    assert_sentinel_untouched(&target2, est2);

    // 3) volume_keys mismatch + broken body -> MismatchedConfig.
    let mut wrong_vol_hdr = Vec::new();
    write_v4_header(
        &mut wrong_vol_hdr,
        &V4HeaderInfo {
            saved_at_ts: 1,
            exclusion_hash: exclusion_config_hash(&cfg),
            roots: &normalize_root_set(std::slice::from_ref(&root)),
            volume_keys: &["other-vol".to_string()],
            explicit_root_keys: &[],
            next_id: 1,
            has_meta: false,
            pool_len: 10,
            dir_count: 0,
            file_count: 0,
        },
    )
    .unwrap();
    wrong_vol_hdr.extend_from_slice(b"junk");
    let mut target3 = sentinel_store();
    let est3 = target3.estimated_bytes();
    assert_eq!(
        read_snapshot_stream(wrong_vol_hdr.as_slice(), &mut target3, &[root], &cfg, &vol),
        SnapshotLoadStatus::MismatchedConfig
    );
    assert_sentinel_untouched(&target3, est3);
}

fn expect_invalid_on_sentinel(bytes: &[u8], root: &Path, cfg: &ExclusionConfig, label: &str) {
    let mut store = sentinel_store();
    let est = store.estimated_bytes();
    let status = read_snapshot_stream(bytes, &mut store, &[root.to_path_buf()], cfg, &[]);
    assert_eq!(
        status,
        SnapshotLoadStatus::InvalidOrCorrupt,
        "case '{label}' must be InvalidOrCorrupt, got {status:?}"
    );
    assert_sentinel_untouched(&store, est);
}

#[test]
fn m4_hostile_header_counts_and_tags_rejected_without_mutation() {
    let root = PathBuf::from(r"D:\m4_hostile_root");
    let cfg = cfg_default();
    let mut st = IndexStore::new();
    let d = st.insert_dir(NO_PARENT, "d", false, false);
    st.insert_file(
        d,
        "f.txt",
        "txt",
        FileCategory::Document,
        5,
        10,
        false,
        false,
    );
    let valid = encode_store_v4(&st, std::slice::from_ref(&root), &cfg, &[]);
    let off = offsets_of(&valid);

    let with_u32_at = |pos: usize, val: u32| -> Vec<u8> {
        let mut v = valid.clone();
        v[pos..pos + 4].copy_from_slice(&val.to_le_bytes());
        v
    };

    for (label, bytes) in [
        ("dir_count=u32::MAX", with_u32_at(off.dir_count, u32::MAX)),
        ("file_count=u32::MAX", with_u32_at(off.file_count, u32::MAX)),
        ("pool_len=u32::MAX", with_u32_at(off.pool_len, u32::MAX)),
        (
            "first_root_str_len=u32::MAX",
            with_u32_at(off.first_root_len, u32::MAX),
        ),
        (
            "dir_count=10M exceeds body byte budget",
            with_u32_at(off.dir_count, 10_000_000),
        ),
        (
            "file_count=10M exceeds body byte budget",
            with_u32_at(off.file_count, 10_000_000),
        ),
    ] {
        expect_invalid_on_sentinel(&bytes, &root, &cfg, label);
    }

    // roots.len() = 2000 -> would hit first_root_len patch? Already tested; now has_meta = 2.
    let mut hm2 = valid.clone();
    hm2[off.has_meta] = 2;
    expect_invalid_on_sentinel(&hm2, &root, &cfg, "has_meta=2");

    // roots.len() = 2000 (exceeds MAX_HEADER_LIST_ITEMS = 1024).
    let mut roots_2000 = Vec::new();
    roots_2000.extend_from_slice(SNAPSHOT_MAGIC);
    roots_2000.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    roots_2000.extend_from_slice(&1_700_000_000i64.to_le_bytes());
    roots_2000.extend_from_slice(&exclusion_config_hash(&cfg).to_le_bytes());
    roots_2000.extend_from_slice(&2000u32.to_le_bytes());
    for _ in 0..2000 {
        roots_2000.extend_from_slice(&0u32.to_le_bytes());
    }
    roots_2000.extend_from_slice(&[0u8; 64]);
    expect_invalid_on_sentinel(&roots_2000, &root, &cfg, "roots.len()=2000");

    // Header string item length u32::MAX.
    let mut bad_item_len = valid[..off.roots_count].to_vec();
    bad_item_len.extend_from_slice(&1u32.to_le_bytes());
    bad_item_len.extend_from_slice(&u32::MAX.to_le_bytes());
    bad_item_len.extend_from_slice(&[0u8; 32]);
    expect_invalid_on_sentinel(&bad_item_len, &root, &cfg, "header item len u32::MAX");

    // pool_len moderate but body shorter than min_body_bytes -> InvalidOrCorrupt.
    let mut short_body = valid[..off.body].to_vec();
    short_body.extend_from_slice(&[0u8; 4]); // only 4 bytes of body while pool+records large
    expect_invalid_on_sentinel(&short_body, &root, &cfg, "short body vs counts");
}

struct RawSpec {
    roots: Vec<String>,
    has_meta: bool,
    pool: Vec<u8>,
    dirs: Vec<(u32, u32, u16, u8)>,
    files: Vec<(u32, u32, u16, u8, u8)>,
    metas: Vec<(u64, i64, u64)>,
    sparse_raw: Option<Vec<u8>>,
}

fn build_raw_v4(spec: &RawSpec, exclusion_hash: u64) -> Vec<u8> {
    let mut out = Vec::new();
    write_v4_header(
        &mut out,
        &V4HeaderInfo {
            saved_at_ts: 1_700_000_000,
            exclusion_hash,
            roots: &spec.roots,
            volume_keys: &[],
            explicit_root_keys: &[],
            next_id: 100,
            has_meta: spec.has_meta,
            pool_len: spec.pool.len() as u32,
            dir_count: spec.dirs.len() as u32,
            file_count: spec.files.len() as u32,
        },
    )
    .unwrap();
    out.extend_from_slice(&spec.pool);
    for (p, o, l, fl) in &spec.dirs {
        out.extend_from_slice(&p.to_le_bytes());
        out.extend_from_slice(&o.to_le_bytes());
        out.extend_from_slice(&l.to_le_bytes());
        out.push(*fl);
    }
    for (i, (p, o, l, c, fl)) in spec.files.iter().enumerate() {
        out.extend_from_slice(&p.to_le_bytes());
        out.extend_from_slice(&o.to_le_bytes());
        out.extend_from_slice(&l.to_le_bytes());
        out.push(*c);
        out.push(*fl);
        if spec.has_meta {
            let (sz, m, cr) = spec.metas.get(i).copied().unwrap_or((0, 0, 0));
            out.extend_from_slice(&sz.to_le_bytes());
            out.extend_from_slice(&m.to_le_bytes());
            out.extend_from_slice(&cr.to_le_bytes());
        }
    }
    if !spec.has_meta {
        match &spec.sparse_raw {
            Some(raw) => out.extend_from_slice(raw),
            None => out.extend_from_slice(&0u32.to_le_bytes()),
        }
    }
    out
}

fn sparse_raw_bytes(records: &[(u32, u64)]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&(records.len() as u32).to_le_bytes());
    for (idx, ts) in records {
        v.extend_from_slice(&idx.to_le_bytes());
        v.extend_from_slice(&ts.to_le_bytes());
    }
    v
}

#[test]
fn m4_hostile_sparse_section_rejected_without_mutation() {
    let root = PathBuf::from(r"D:\m4_sparse_root");
    let cfg = cfg_default();
    let excl = exclusion_config_hash(&cfg);
    let roots = normalize_root_set(std::slice::from_ref(&root));
    let pool = b"hello.txt".to_vec();

    let mk = |sparse: Vec<u8>, file_count: usize| -> RawSpec {
        RawSpec {
            roots: roots.clone(),
            has_meta: false,
            pool: pool.clone(),
            dirs: vec![(NO_PARENT, 0, 0, 0)],
            files: (0..file_count)
                .map(|_| (0, 0, 9, category_to_u8(FileCategory::Document), 0))
                .collect(),
            metas: Vec::new(),
            sparse_raw: Some(sparse),
        }
    };

    let good = build_raw_v4(&mk(sparse_raw_bytes(&[(0, 12345)]), 1), excl);
    let mut ok_store = IndexStore::new();
    assert!(matches!(
        read_snapshot_stream(
            good.as_slice(),
            &mut ok_store,
            std::slice::from_ref(&root),
            &cfg,
            &[]
        ),
        SnapshotLoadStatus::Loaded { .. }
    ));
    assert_eq!(ok_store.created_ts(0), Some(12345));

    let cases = [
        (
            "sparse_count > file_count",
            build_raw_v4(&mk(sparse_raw_bytes(&[(0, 10), (1, 20)]), 1), excl),
        ),
        (
            "duplicate nonzero file_idx",
            build_raw_v4(&mk(sparse_raw_bytes(&[(0, 10), (0, 20)]), 1), excl),
        ),
        (
            "out-of-bounds file_idx == file_count",
            build_raw_v4(&mk(sparse_raw_bytes(&[(1, 10)]), 1), excl),
        ),
        (
            "out-of-bounds file_idx == u32::MAX",
            build_raw_v4(&mk(sparse_raw_bytes(&[(u32::MAX, 10)]), 2), excl),
        ),
        ("sparse record bytes truncated inside budget", {
            let mut raw = Vec::new();
            raw.extend_from_slice(&2u32.to_le_bytes());
            raw.extend_from_slice(&0u32.to_le_bytes());
            raw.extend_from_slice(&10u64.to_le_bytes());
            raw.extend_from_slice(&1u32.to_le_bytes());
            raw.extend_from_slice(&[0u8; 4]);
            build_raw_v4(
                &RawSpec {
                    sparse_raw: Some(raw),
                    ..mk(Vec::new(), 2)
                },
                excl,
            )
        }),
    ];
    for (label, bytes) in &cases {
        expect_invalid_on_sentinel(bytes, &root, &cfg, label);
    }
}

#[test]
fn m4_sparse_duplicate_zero_ts_file_idx_rejected() {
    let root = PathBuf::from(r"D:\m4_sparse_root");
    let cfg = cfg_default();
    let excl = exclusion_config_hash(&cfg);
    let roots = normalize_root_set(std::slice::from_ref(&root));

    let mut failures = Vec::new();
    for (label, records, n_files) in [
        (
            "duplicate idx where first ts=0",
            vec![(0u32, 0u64), (0u32, 99u64)],
            2usize,
        ),
        (
            "duplicate idx where both ts=0",
            vec![(0u32, 0u64), (0u32, 0u64)],
            2usize,
        ),
        (
            "duplicate idx where middle record has ts=0",
            vec![(0u32, 50u64), (0u32, 0u64), (0u32, 60u64)],
            3usize,
        ),
        (
            "duplicate idx with nonzero then zero ts",
            vec![(0u32, 50u64), (0u32, 0u64)],
            2usize,
        ),
    ] {
        let spec = RawSpec {
            roots: roots.clone(),
            has_meta: false,
            pool: b"hello.txt".to_vec(),
            dirs: vec![(NO_PARENT, 0, 0, 0)],
            files: (0..n_files)
                .map(|_| (0, 0, 9, category_to_u8(FileCategory::Document), 0))
                .collect(),
            metas: Vec::new(),
            sparse_raw: Some(sparse_raw_bytes(&records)),
        };
        let bytes = build_raw_v4(&spec, excl);
        let mut store = sentinel_store();
        let est = store.estimated_bytes();
        let status = read_snapshot_stream(
            bytes.as_slice(),
            &mut store,
            std::slice::from_ref(&root),
            &cfg,
            &[],
        );
        if status != SnapshotLoadStatus::InvalidOrCorrupt {
            failures.push(format!(
                "{label}: expected InvalidOrCorrupt, got {status:?} (store file_count became {}, expected untouched 1)",
                store.file_count()
            ));
        } else if store.file_count() != 1 || store.estimated_bytes() != est {
            failures.push(format!("{label}: rejected but sentinel store was mutated"));
        }
    }
    assert!(
        failures.is_empty(),
        "sparse duplicate file_idx cases were accepted:\n{}",
        failures.join("\n")
    );
}

#[test]
fn m4_hostile_body_structures_rejected_without_mutation() {
    let root = PathBuf::from(r"D:\m4_body_root");
    let cfg = cfg_default();
    let excl = exclusion_config_hash(&cfg);
    let roots = normalize_root_set(std::slice::from_ref(&root));

    let mk_meta =
        |pool: Vec<u8>, dirs: Vec<(u32, u32, u16, u8)>, files: Vec<(u32, u32, u16, u8, u8)>| {
            let metas = files.iter().map(|_| (1u64, 2i64, 3u64)).collect();
            RawSpec {
                roots: roots.clone(),
                has_meta: true,
                pool,
                dirs,
                files,
                metas,
                sparse_raw: None,
            }
        };
    let doc = category_to_u8(FileCategory::Document);

    let base_bytes = build_raw_v4(
        &mk_meta(
            b"abc.txt".to_vec(),
            vec![(NO_PARENT, 0, 0, 0)],
            vec![(0, 0, 3, doc, 0)],
        ),
        excl,
    );
    let mut trailing = base_bytes.clone();
    trailing.push(0x42);
    expect_invalid_on_sentinel(&trailing, &root, &cfg, "trailing 1 extra byte");

    let self_loop = build_raw_v4(
        &mk_meta(b"a".to_vec(), vec![(0, 0, 1, 0)], vec![(0, 0, 1, doc, 0)]),
        excl,
    );
    expect_invalid_on_sentinel(&self_loop, &root, &cfg, "dir self-loop");

    let two_cycle = build_raw_v4(
        &mk_meta(
            b"ab".to_vec(),
            vec![(1, 0, 1, 0), (0, 1, 1, 0)],
            vec![(0, 0, 1, doc, 0)],
        ),
        excl,
    );
    expect_invalid_on_sentinel(&two_cycle, &root, &cfg, "2-dir cycle");

    let oob_span = build_raw_v4(
        &mk_meta(
            b"abc".to_vec(),
            vec![(NO_PARENT, 0, 0, 0)],
            vec![(0, 1, 10, doc, 0)],
        ),
        excl,
    );
    expect_invalid_on_sentinel(&oob_span, &root, &cfg, "span exceeds pool");

    let mid_utf8 = build_raw_v4(
        &mk_meta(
            "你好".as_bytes().to_vec(),
            vec![(NO_PARENT, 0, 0, 0)],
            vec![(0, 1, 3, doc, 0)],
        ),
        excl,
    );
    expect_invalid_on_sentinel(&mid_utf8, &root, &cfg, "mid-char UTF-8 span");

    let bad_pool = build_raw_v4(
        &mk_meta(
            vec![0xFF, 0xFE],
            vec![(NO_PARENT, 0, 1, 0)],
            vec![(0, 0, 1, doc, 0)],
        ),
        excl,
    );
    expect_invalid_on_sentinel(&bad_pool, &root, &cfg, "non-UTF8 pool");

    for tag in [10u8, 255u8] {
        let bad_cat = build_raw_v4(
            &mk_meta(
                b"abc.txt".to_vec(),
                vec![(NO_PARENT, 0, 0, 0)],
                vec![(0, 0, 3, tag, 0)],
            ),
            excl,
        );
        expect_invalid_on_sentinel(&bad_cat, &root, &cfg, "invalid category tag");
    }

    let file_oob_parent = build_raw_v4(
        &mk_meta(
            b"abc".to_vec(),
            vec![(NO_PARENT, 0, 0, 0)],
            vec![(3, 0, 3, doc, 0)],
        ),
        excl,
    );
    expect_invalid_on_sentinel(&file_oob_parent, &root, &cfg, "file parent OOB");
    let dir_oob_parent = build_raw_v4(
        &mk_meta(
            b"abc".to_vec(),
            vec![(NO_PARENT, 0, 0, 0), (5, 0, 1, 0)],
            vec![(0, 0, 3, doc, 0)],
        ),
        excl,
    );
    expect_invalid_on_sentinel(&dir_oob_parent, &root, &cfg, "dir parent OOB");
}

fn pool_text_of(store: &IndexStore) -> String {
    let max_end = store
        .dirs()
        .iter()
        .map(|d| d.name_off + u32::from(d.name_len))
        .chain(
            store
                .files()
                .iter()
                .map(|f| f.name_off + u32::from(f.name_len)),
        )
        .max()
        .unwrap_or(0);
    assert!(max_end <= u32::from(u16::MAX));
    store.pool_str(0, max_end as u16).to_string()
}

fn find_live_file(s: &IndexStore, name: &str) -> usize {
    (0..s.files().len())
        .find(|&i| {
            s.files()[i].is_alive()
                && s.pool_str(s.files()[i].name_off, s.files()[i].name_len) == name
        })
        .expect("expected live file name present")
}

fn build_usn_store_with_tombstones() -> (IndexStore, PathBuf) {
    let mut store = IndexStore::new();
    let root_path = PathBuf::from(r"D:\USNRoot");
    let r = store.insert_dir(NO_PARENT, r"D:\USNRoot", false, false);
    let sub = store.insert_dir(r, "项目资料", false, false);
    let hidden_explicit = store.insert_dir(r, "私密目录", true, false);
    let dead_dir = store.insert_dir(r, "废弃目录_超长死字符串标识999888", false, false);

    // Folder FileNode entries reuse DirNode span and keep meta == None (size=0, modified=0).
    store.insert_file_returning_index(r, "项目资料", "", FileCategory::Folder, 0, 0, false, false);
    store.insert_file_returning_index(
        sub,
        "季度报告_保持.docx",
        "docx",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
    store.upsert_file_returning_index(
        sub,
        "归档2025.txt",
        "txt",
        FileCategory::Document,
        0,
        0,
        false,
        false,
        Some(1_700_000_555),
    );
    store.upsert_file_returning_index(
        r,
        "超长创建时间.md",
        "md",
        FileCategory::Document,
        0,
        0,
        false,
        false,
        Some(4_600_000_000),
    );
    store.upsert_file_returning_index(
        r,
        "pinyin_jiushou.rs",
        "rs",
        FileCategory::Code,
        0,
        0,
        false,
        false,
        None,
    );
    store.upsert_file_returning_index(
        hidden_explicit,
        "keeper_notes.md",
        "md",
        FileCategory::Document,
        0,
        0,
        false,
        false,
        Some(55_000_111),
    );

    let dead_file_idx = store.insert_file_returning_index(
        sub,
        "死文件独有标记_池压缩后必须消失_abcdefg.txt",
        "txt",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
    assert!(store.remove_file_by_index(dead_file_idx));

    store.insert_file_returning_index(
        dead_dir,
        "死目录内文件_墓碑不残留_112233.txt",
        "txt",
        FileCategory::Document,
        0,
        0,
        false,
        false,
    );
    store.remove_path(Path::new(r"D:\USNRoot\废弃目录_超长死字符串标识999888"));

    store.set_explicit_roots(&[
        PathBuf::from(r"D:\USNRoot"),
        PathBuf::from(r"D:\USNRoot\私密目录"),
    ]);

    assert_eq!(
        store.created_ts(find_live_file(&store, "超长创建时间.md")),
        Some(4_600_000_000)
    );
    assert_eq!(
        store.created_ts(find_live_file(&store, "pinyin_jiushou.rs")),
        None
    );
    assert!(
        store.files().len() > store.len(),
        "expected dead file slots before save"
    );
    assert!(
        store.dirs().len() > store.dir_count(),
        "expected dead dir slots before save"
    );
    (store, root_path)
}

#[test]
fn m4_usn_mode_sparse_created_and_tombstone_compaction_round_trip() {
    let (source, root) = build_usn_store_with_tombstones();
    let cfg = ExclusionConfig {
        exclude_hidden: true,
        ..cfg_default()
    };
    let vol = vec!["vol-usn-1".to_string()];
    let bytes = encode_store_v4(&source, std::slice::from_ref(&root), &cfg, &vol);
    let off = offsets_of(&bytes);
    assert_eq!(
        bytes[off.has_meta], 0,
        "USN fixture must encode has_meta == 0"
    );

    let mut restored = IndexStore::new();
    restored.replace_apps(vec![make_app(r"D:\Apps\KeptFresh.exe", "KeptFresh.exe")]);
    let status = read_snapshot_stream(
        bytes.as_slice(),
        &mut restored,
        std::slice::from_ref(&root),
        &cfg,
        &vol,
    );
    assert!(
        matches!(status, SnapshotLoadStatus::Loaded { .. }),
        "got {status:?}"
    );

    assert_eq!(restored.dir_count(), source.dir_count());
    assert_eq!(restored.file_count(), source.file_count());
    assert_eq!(restored.len(), source.len());
    assert_eq!(restored.apps().len(), 1);
    assert_eq!(restored.apps()[0].name, "KeptFresh.exe");

    let pool_text = pool_text_of(&restored);
    assert!(!pool_text.contains("废弃目录_超长死字符串标识999888"));
    assert!(!pool_text.contains("死文件独有标记"));
    assert!(!pool_text.contains("死目录内文件"));
    assert!(pool_text.contains("季度报告_保持.docx"));

    assert_eq!(
        restored.created_ts(find_live_file(&restored, "归档2025.txt")),
        Some(1_700_000_555)
    );
    assert_eq!(
        restored.created_ts(find_live_file(&restored, "超长创建时间.md")),
        Some(4_600_000_000)
    );
    assert_eq!(
        restored.created_ts(find_live_file(&restored, "keeper_notes.md")),
        Some(55_000_111)
    );
    assert_eq!(
        restored.created_ts(find_live_file(&restored, "pinyin_jiushou.rs")),
        None
    );

    // Folder FileNode shares its DirNode name span (appears once in compacted pool).
    let folder_file = restored
        .files()
        .iter()
        .find(|f| {
            f.is_alive() && f.is_dir() && restored.pool_str(f.name_off, f.name_len) == "项目资料"
        })
        .expect("live Folder FileNode present");
    let folder_dir = restored
        .dirs()
        .iter()
        .find(|d| d.alive && restored.pool_str(d.name_off, d.name_len) == "项目资料")
        .expect("live DirNode present");
    assert_eq!(
        (folder_file.name_off, folder_file.name_len),
        (folder_dir.name_off, folder_dir.name_len),
        "Folder FileNode must reuse DirNode pool span"
    );
    assert_eq!(pool_text.matches("项目资料").count(), 1);

    // explicit_root_keys round-trip: hidden explicit root protected in prune, sibling not.
    assert!(
        restored
            .dirs()
            .iter()
            .any(|d| d.alive && restored.pool_str(d.name_off, d.name_len) == "私密目录")
    );
    let matcher = ExclusionMatcher::compile(&cfg).unwrap();
    restored.prune(&matcher);
    assert!(
        restored
            .dirs()
            .iter()
            .any(|d| d.alive && restored.pool_str(d.name_off, d.name_len) == "私密目录"),
        "explicit_root_keys must survive round-trip and protect hidden explicit root"
    );

    // Pinyin initials search (季度报告 -> jdbg) on restored store via SearchEngine.
    let engine = SearchEngine::new();
    let mru = HashMap::new();
    let g = AtomicU64::new(7);
    let (hits, _) = engine
        .search(&restored, "jdbg", FileCategory::All, 20, &mru, &g, 7)
        .unwrap();
    assert!(hits.iter().any(|h| h.title == "季度报告_保持.docx"));
}

#[test]
fn m4_usn_mode_engine_persist_stream_and_load_reader_round_trip() {
    let (source, root) = build_usn_store_with_tombstones();
    let cfg = ExclusionConfig {
        exclude_hidden: false,
        ..cfg_default()
    };
    let seed_bytes = encode_store_v4(&source, std::slice::from_ref(&root), &cfg, &[]);

    let engine_a = FallbackIndexEngine::new(cfg.clone()).unwrap();
    let st = engine_a
        .load_snapshot_reader(Cursor::new(seed_bytes), std::slice::from_ref(&root))
        .unwrap();
    assert!(matches!(st, SnapshotLoadStatus::Loaded { .. }));
    assert!(engine_a.with_store(|s| s.files().len() == s.len()));

    // Create fresh tombstones and dirty generation by excluding 'rs' files (meta stays None).
    let mut cfg2 = cfg.clone();
    cfg2.rules.push(ExclusionRule {
        id: "drop_rs".into(),
        kind: ExclusionRuleKind::Extension,
        pattern: "rs".into(),
        enabled: true,
        source_pack: None,
    });
    let diff = engine_a.apply_exclusion_config(cfg2.clone()).unwrap();
    assert_eq!(diff.newly_excluded_count, 1);
    assert!(engine_a.is_snapshot_dirty());
    assert!(engine_a.with_store(|s| s.files().len() > s.len()));

    let tmp = TempDir::new().unwrap();
    let snap_file = tmp.path().join("usn_stream.snap");
    engine_a
        .persist_snapshot_stream(
            |wf| {
                let f = fs::File::create(&snap_file).map_err(NianovaError::Io)?;
                let mut bw = BufWriter::new(f);
                let ok = wf(&mut bw)?;
                assert!(ok);
                bw.flush().map_err(NianovaError::Io)?;
                Ok(())
            },
            || -> nianova_ext_sdk::Result<()> {
                panic!("delete_stale must not be called on a healthy persist");
            },
        )
        .unwrap();
    assert!(!engine_a.is_snapshot_dirty());

    let raw_bytes = fs::read(&snap_file).unwrap();
    let off = offsets_of(&raw_bytes);
    assert_eq!(
        raw_bytes[off.has_meta], 0,
        "engine store must remain has_meta == 0"
    );

    let engine_b = FallbackIndexEngine::new(cfg2.clone()).unwrap();
    engine_b.set_apps(vec![make_app(
        r"D:\Apps\PreloadedFresh.exe",
        "PreloadedFresh.exe",
    )]);
    let st = engine_b
        .load_snapshot_reader(BufReader::new(fs::File::open(&snap_file).unwrap()), &[root])
        .unwrap();
    match st {
        SnapshotLoadStatus::Loaded {
            file_count,
            dir_count,
            ..
        } => {
            assert_eq!(file_count, engine_a.stats().file_count);
            assert_eq!(dir_count, engine_a.stats().dir_count);
        }
        other => panic!("expected Loaded, got {other:?}"),
    }
    assert!(!engine_b.is_snapshot_dirty());
    assert_eq!(engine_b.stats().file_count, engine_a.stats().file_count);

    let mru = HashMap::new();
    let g2 = engine_b.next_query_gen();
    let (hits_txt, _) = engine_b
        .search("归档2025", FileCategory::All, 10, &mru, g2)
        .unwrap();
    assert_eq!(hits_txt.len(), 1);
    assert_eq!(hits_txt[0].title, "归档2025.txt");

    let g3 = engine_b.next_query_gen();
    let (dead_rs, _) = engine_b
        .search("pinyin_jiushou", FileCategory::All, 10, &mru, g3)
        .unwrap();
    assert!(dead_rs.is_empty());

    assert!(engine_b.with_store(|s| s.apps().iter().any(|a| a.name == "PreloadedFresh.exe")));
    engine_a.stop();
    engine_b.stop();
}

#[test]
fn m4_meta_mode_large_negative_timestamps_and_tombstone_round_trip() {
    let cfg = cfg_default();
    let root = PathBuf::from(r"D:\meta_m4_root");
    let mut source = IndexStore::new();
    let r = source.insert_dir(NO_PARENT, r"D:\meta_m4_root", false, false);
    let sub = source.insert_dir(r, "资料库", false, false);
    let dead_d = source.insert_dir(r, "过时目录死字符串_M4", false, false);

    source.insert_file_returning_index(r, "资料库", "", FileCategory::Folder, 0, 0, false, false);

    source.upsert_file_returning_index(
        sub,
        "超大镜像_vhdx.bin",
        "bin",
        FileCategory::Other,
        5_500_000_000,
        -987_654_321,
        false,
        false,
        Some(4_500_000_123),
    );
    source.upsert_file_returning_index(
        r,
        "极值时间戳.txt",
        "txt",
        FileCategory::Document,
        u64::MAX,
        i64::MIN + 12345,
        false,
        false,
        Some(u64::MAX),
    );
    let dead_f = source.insert_file_returning_index(
        sub,
        "删除的大文件_墓碑不编码_88887777.bin",
        "bin",
        FileCategory::Other,
        99_999_999_999,
        -5,
        false,
        false,
    );
    assert!(source.remove_file_by_index(dead_f));
    source.insert_file_returning_index(
        dead_d,
        "死目录内元数据文件_xyz.txt",
        "txt",
        FileCategory::Document,
        12,
        -99,
        false,
        false,
    );
    source.remove_path(Path::new(r"D:\meta_m4_root\过时目录死字符串_M4"));
    assert!(source.files().len() > source.len());
    assert!(source.dirs().len() > source.dir_count());

    let vol: Vec<String> = Vec::new();
    let bytes = encode_store_v4(&source, std::slice::from_ref(&root), &cfg, &vol);
    let off = offsets_of(&bytes);
    assert_eq!(
        bytes[off.has_meta], 1,
        "meta fixture must encode has_meta == 1"
    );

    let mut restored = IndexStore::new();
    restored.replace_apps(vec![make_app(r"D:\Apps\MetaApp.exe", "MetaApp.exe")]);
    let st = read_snapshot_stream(
        bytes.as_slice(),
        &mut restored,
        std::slice::from_ref(&root),
        &cfg,
        &vol,
    );
    assert!(
        matches!(st, SnapshotLoadStatus::Loaded { .. }),
        "got {st:?}"
    );

    assert_eq!(restored.dir_count(), source.dir_count());
    assert_eq!(restored.file_count(), source.file_count());
    assert_eq!(restored.len(), source.len());
    assert_eq!(restored.apps().len(), 1);
    assert_eq!(restored.apps()[0].name, "MetaApp.exe");

    let rb = find_live_file(&restored, "超大镜像_vhdx.bin");
    assert_eq!(restored.size_bytes(rb), 5_500_000_000);
    assert_eq!(restored.modified_ts(rb), -987_654_321);
    assert_eq!(restored.created_ts(rb), Some(4_500_000_123));

    let rm = find_live_file(&restored, "极值时间戳.txt");
    assert_eq!(restored.size_bytes(rm), u64::MAX);
    assert_eq!(restored.modified_ts(rm), i64::MIN + 12345);
    assert_eq!(restored.created_ts(rm), Some(u64::MAX));

    let pool_text = pool_text_of(&restored);
    assert!(!pool_text.contains("删除的大文件_墓碑不编码"));
    assert!(!pool_text.contains("过时目录死字符串_M4"));
    assert_eq!(pool_text.matches("资料库").count(), 1);

    // explicit_root_keys: compare prune result between source (with explicit root key) and
    // round-tripped destination (both exclude_hidden=true).
    let mut exp_src = IndexStore::new();
    let er = exp_src.insert_dir(NO_PARENT, r"D:\ExpRoot", false, false);
    exp_src.insert_dir(er, "私密子目录", true, false);
    exp_src.insert_dir(er, "另一隐藏目录", true, false);
    exp_src.set_explicit_roots(&[PathBuf::from(r"D:\ExpRoot\私密子目录")]);
    let exp_bytes = encode_store_v4(&exp_src, &[PathBuf::from(r"D:\ExpRoot")], &cfg, &[]);
    let mut exp_dst = IndexStore::new();
    assert!(matches!(
        read_snapshot_stream(
            exp_bytes.as_slice(),
            &mut exp_dst,
            &[PathBuf::from(r"D:\ExpRoot")],
            &cfg,
            &[]
        ),
        SnapshotLoadStatus::Loaded { .. }
    ));
    let hidden_cfg = ExclusionConfig {
        exclude_hidden: true,
        ..cfg_default()
    };
    let m_src = ExclusionMatcher::compile(&hidden_cfg).unwrap();
    exp_src.prune(&m_src);
    exp_dst.prune(&m_src);
    assert_eq!(exp_src.dir_count(), exp_dst.dir_count());
    assert!(
        exp_dst
            .dirs()
            .iter()
            .any(|d| d.alive && exp_dst.pool_str(d.name_off, d.name_len) == "私密子目录"),
        "protected explicit hidden dir survived prune; got dir_count={}",
        exp_dst.dir_count()
    );
}

#[test]
fn m4_persist_snapshot_stream_dirty_and_delete_stale_semantics() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    fs::write(root.join("a_doc.txt"), b"hello world").unwrap();
    let engine = FallbackIndexEngine::new(cfg_default()).unwrap();
    engine.start_full_scan(vec![root.clone()]);
    engine.wait_for_scan_test();
    assert!(!engine.stats().is_scanning);
    assert!(engine.is_snapshot_dirty());

    // 1) write returns Err after producer succeeds -> stays dirty, delete_stale NOT called.
    let delete_calls = Cell::new(0);
    let write_calls = Cell::new(0);
    let err = engine.persist_snapshot_stream(
        |wf| {
            write_calls.set(write_calls.get() + 1);
            let mut sink = Vec::new();
            let ok = wf(&mut sink)?;
            assert!(ok);
            assert!(!sink.is_empty());
            Err(NianovaError::Storage("simulated disk full".into()))
        },
        || -> nianova_ext_sdk::Result<()> {
            delete_calls.set(delete_calls.get() + 1);
            Ok(())
        },
    );
    assert!(err.is_err());
    assert_eq!(write_calls.get(), 1);
    assert_eq!(delete_calls.get(), 0);
    assert!(engine.is_snapshot_dirty());

    // 2) Producer fails due to failing underlying Write mid-stream -> Err, stays dirty.
    struct FailingWriter {
        remaining_ok: usize,
    }
    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.remaining_ok == 0 {
                return Err(io::Error::other("disk full mid-stream"));
            }
            let n = buf.len().min(self.remaining_ok);
            self.remaining_ok -= n;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let err2 = engine.persist_snapshot_stream(
        |wf| {
            let mut fw = FailingWriter { remaining_ok: 8 };
            let _ok = wf(&mut fw)?;
            Ok(())
        },
        || -> nianova_ext_sdk::Result<()> {
            panic!("delete_stale must not run on write I/O error");
        },
    );
    assert!(err2.is_err());
    assert!(engine.is_snapshot_dirty());

    // 3) Successful write advances saved_gen; subsequent clean call is a no-op.
    let mut persisted_bytes: Vec<u8> = Vec::new();
    engine
        .persist_snapshot_stream(
            |wf| {
                let ok = wf(&mut persisted_bytes)?;
                assert!(ok);
                Ok(())
            },
            || panic!("unexpected delete_stale on success"),
        )
        .unwrap();
    assert!(!engine.is_snapshot_dirty());
    let mut second_write_called = false;
    engine
        .persist_snapshot_stream(
            |_wf| {
                second_write_called = true;
                Ok(())
            },
            || panic!("clean engine must not delete_stale"),
        )
        .unwrap();
    assert!(!second_write_called);

    // 4) Empty index (dirty exclusion config while store empty) -> delete_stale + advance saved_gen.
    let det = FallbackIndexEngine::new(cfg_default()).unwrap();
    let mut dirty_cfg = cfg_default();
    dirty_cfg.max_file_size_bytes = Some(1_000_000);
    det.apply_exclusion_config(dirty_cfg).unwrap();
    assert!(det.is_snapshot_dirty());
    assert!(det.with_store(|s| s.is_empty()));
    let det_writes = Cell::new(0);
    let det_deletes = Cell::new(0);
    det.persist_snapshot_stream(
        |_wf| {
            det_writes.set(det_writes.get() + 1);
            Ok(())
        },
        || -> nianova_ext_sdk::Result<()> {
            det_deletes.set(det_deletes.get() + 1);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(det_writes.get(), 0, "empty index must not call write");
    assert_eq!(det_deletes.get(), 1, "empty index must call delete_stale");
    assert!(
        !det.is_snapshot_dirty(),
        "empty index ack advances saved_gen"
    );
    det.stop();

    // 5) pending_rescan = true -> delete_stale + advance saved_gen.
    let rescan_engine = FallbackIndexEngine::new(ExclusionConfig {
        max_file_size_bytes: Some(1),
        ..cfg_default()
    })
    .unwrap();
    fs::write(root.join("keep_big.txt"), b"longer than one byte").unwrap();
    rescan_engine.set_paused(true);
    rescan_engine.start_full_scan(vec![root.clone()]);
    rescan_engine.wait_for_scan_test();
    let _ = rescan_engine.apply_exclusion_config(cfg_default()).unwrap();
    assert!(rescan_engine.is_snapshot_dirty());
    let rr_writes = Cell::new(0);
    let rr_deletes = Cell::new(0);
    rescan_engine
        .persist_snapshot_stream(
            |_wf| {
                rr_writes.set(rr_writes.get() + 1);
                Ok(())
            },
            || -> nianova_ext_sdk::Result<()> {
                rr_deletes.set(rr_deletes.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(rr_writes.get(), 0);
    assert_eq!(rr_deletes.get(), 1);
    assert!(!rescan_engine.is_snapshot_dirty());
    rescan_engine.stop();
    engine.stop();
}

struct CountingWriter {
    bytes: usize,
}
impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn m4_write_snapshot_stream_respects_128mib_cap() {
    let mut store = IndexStore::new();
    let d = store.insert_dir(NO_PARENT, "d", false, false);
    // 1,000,000 files with 129-byte names => ~129 MB pool + 12 MB records > 128 MiB cap.
    let base_name = format!("{}_{}", "n".repeat(120), "x");
    assert_eq!(base_name.len(), 122);
    for i in 0..1_000_000usize {
        let name = format!("{i:07}_{base_name}");
        store.insert_file_returning_index(
            d,
            &name,
            "txt",
            FileCategory::Document,
            0,
            0,
            false,
            false,
        );
    }
    let root = PathBuf::from(r"D:\m4_oversize_root");
    let cfg = cfg_default();
    let mut cw = CountingWriter { bytes: 0 };
    let t0 = std::time::Instant::now();
    let wrote = write_snapshot_stream(
        &mut cw,
        &store,
        1_700_000_000,
        std::slice::from_ref(&root),
        exclusion_config_hash(&cfg),
        &[],
    )
    .unwrap();
    let elapsed = t0.elapsed();
    assert!(!wrote, "oversized snapshot must return Ok(false)");
    assert!(
        cw.bytes <= MAX_SNAPSHOT_BYTES && MAX_SNAPSHOT_BYTES - cw.bytes < 12,
        "LimitedWriter must stop within one 12-byte record of 128 MiB cap, got {}",
        cw.bytes
    );
    assert!(elapsed.as_secs() < 60);
}

#[test]
fn m4_hybrid_engine_connected_persist_stream_is_noop_and_load_rejected() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use nianova_platform::{PlatformIpcListener, PlatformIpcStream};

    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let pipe_name = format!(
        "nianova.m4.test.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let listener = PlatformIpcListener::bind(&pipe_name, None).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let accept_thread = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Acquire) {
            let Ok(stream) = listener.accept() else {
                if stop_thread.load(Ordering::Acquire) {
                    break;
                }
                continue;
            };
            let s2 = Arc::clone(&stop_thread);
            std::thread::spawn(move || serve_m4_mock_client(stream, s2));
        }
    });

    let root = PathBuf::from(r"D:\m4_hybrid_root");
    let cfg = cfg_default();
    let hybrid = HybridIndexEngine::new(cfg.clone(), Some(pipe_name.clone())).unwrap();
    assert!(hybrid.try_connect_initial_bound_roots(Vec::new(), &[]));

    let write_called = Cell::new(0);
    let delete_called = Cell::new(0);
    hybrid
        .persist_snapshot_stream(
            |_wf| {
                write_called.set(write_called.get() + 1);
                Ok(())
            },
            || -> nianova_ext_sdk::Result<()> {
                delete_called.set(delete_called.get() + 1);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        write_called.get(),
        0,
        "connected mode must not invoke write"
    );
    assert_eq!(
        delete_called.get(),
        0,
        "connected mode must not invoke delete_stale"
    );

    let mut st = IndexStore::new();
    let d = st.insert_dir(NO_PARENT, "d", false, false);
    st.insert_file(
        d,
        "x.txt",
        "txt",
        FileCategory::Document,
        1,
        2,
        false,
        false,
    );
    let snap = encode_store_v4(&st, std::slice::from_ref(&root), &cfg, &[]);
    let lstat = hybrid
        .load_snapshot_reader(Cursor::new(snap), &[root])
        .unwrap();
    assert_eq!(lstat, SnapshotLoadStatus::MismatchedConfig);
    assert_eq!(
        hybrid.stats().file_count,
        0,
        "connected load must not populate local store"
    );

    hybrid.stop();
    stop.store(true, Ordering::Release);
    let _ = PlatformIpcStream::connect(&pipe_name, 300);
    let _ = accept_thread.join();
}

fn serve_m4_mock_client(
    mut stream: nianova_platform::PlatformIpcStream,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::io::ErrorKind;
    use std::time::Duration;

    use nianova_ipc::{
        IndexModeDto, IndexRequest, IndexResponse, IndexStatusDto, PROTOCOL_VERSION, RuleDiffDto,
        read_frame, write_frame,
    };

    let _ = stream.set_io_timeout(Some(Duration::from_millis(100)));
    while !stop.load(std::sync::atomic::Ordering::Acquire) {
        let req: IndexRequest = match read_frame(&mut stream) {
            Ok(req) => req,
            Err(nianova_ipc::IpcFrameError::Io(ref e))
                if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => return,
        };
        if stop.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let resp = match req {
            IndexRequest::Ping => IndexResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                service_version: "m4-mock".into(),
            },
            IndexRequest::SetExclusions { .. } => IndexResponse::ExclusionsApplied(RuleDiffDto {
                has_additions: false,
                has_removals: false,
                needs_full_rescan: false,
                removed_dirs: Vec::new(),
                newly_excluded_count: 0,
            }),
            IndexRequest::SetPaused { .. }
            | IndexRequest::SetAppCatalogPaths { .. }
            | IndexRequest::SetRoots { .. }
            | IndexRequest::SetBoundRoots { .. } => IndexResponse::Ack,
            _ => IndexResponse::Status(IndexStatusDto {
                mode: IndexModeDto::ServiceConnected,
                file_count: 0,
                dir_count: 0,
                last_updated_ts: 0,
                is_paused: false,
                is_scanning: false,
                volumes: Vec::new(),
                service_version: "m4-mock".into(),
                offline_roots: 0,
                volume_epoch: 1,
            }),
        };
        if write_frame(&mut stream, &resp).is_err() {
            return;
        }
    }
}
