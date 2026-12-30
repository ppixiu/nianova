//! Loopback HTTP end-to-end tests for URL validation, redirects, verified downloads,
//! dual-source fallback, zip-slip rejection, cancellation, and shared runtime reuse.
//! All network traffic is restricted to local loopback TCP listeners (offline, deterministic).

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nianova_ext_sdk::{HostOcr, OcrEngineStatus, OcrImage, OcrLanguageInfo, OcrResult};
use nianova_ocr::{
    ArtifactSpec, DownloadError, ModelSpec, OcrManager, OcrStorageDirs, REQUIRED_MODEL_FILES,
    RuntimeSpec, build_http_client, download_artifact_with_fallback, extract_runtime_zip,
    is_runtime_ready, ort_runtime_initialized, runtime_install_dir, validate_download_url,
    verify_runtime_integrity,
};
use nianova_platform::SystemOcrBackend;
use sha2::{Digest, Sha256};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nianova-ocr-dl-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn dirs(&self) -> OcrStorageDirs {
        OcrStorageDirs {
            models_dir: self.0.join("models"),
            runtime_dir: self.0.join("runtime"),
            temp_dir: self.0.join("tmp"),
        }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DummySystemOcr;

impl SystemOcrBackend for DummySystemOcr {
    fn available_languages(&self) -> Vec<OcrLanguageInfo> {
        vec![OcrLanguageInfo {
            tag: "auto".into(),
            display_name: "auto".into(),
        }]
    }

    fn recognize(
        &self,
        _image: &OcrImage,
        _language: Option<&str>,
    ) -> nianova_ext_sdk::Result<OcrResult> {
        Ok(OcrResult {
            engine_id: "system".into(),
            language: None,
            text: String::new(),
            lines: Vec::new(),
            elapsed_ms: 0,
        })
    }
}

// ---------------------------------------------------------------------------
// Minimal loopback HTTP/1.1 server
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum ReplySpec {
    Bytes {
        status: u16,
        body: Vec<u8>,
    },
    Redirect {
        location: String,
    },
    /// Sends `initial_chunks` chunks of `chunk_size` bytes with `chunk_delay` pauses,
    /// then stalls (without closing) for up to `stall_duration` or until `stop` is set.
    StalledAfter {
        body: Vec<u8>,
        chunk_size: usize,
        chunk_delay: Duration,
        initial_chunks: usize,
        stall_duration: Duration,
    },
    /// Streams `body` in `chunk_size` pieces spaced by `chunk_delay` until complete.
    Drip {
        body: Vec<u8>,
        chunk_size: usize,
        chunk_delay: Duration,
    },
}

struct ServerShared {
    routes: Mutex<HashMap<String, ReplySpec>>,
    requests: Mutex<Vec<String>>,
    bytes_sent: AtomicU64,
    active_handlers: AtomicUsize,
    stop: AtomicBool,
}

struct MockHttpServer {
    addr: SocketAddr,
    shared: Arc<ServerShared>,
    accept_handle: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(ServerShared {
            routes: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            bytes_sent: AtomicU64::new(0),
            active_handlers: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });
        let accept_shared = Arc::clone(&shared);
        let accept_handle = std::thread::spawn(move || {
            while !accept_shared.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if accept_shared.stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let conn_shared = Arc::clone(&accept_shared);
                        std::thread::spawn(move || handle_connection(stream, conn_shared));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(3));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        });
        Self {
            addr,
            shared,
            accept_handle: Some(accept_handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url())
    }

    fn set_route(&self, path: &str, spec: ReplySpec) {
        self.shared
            .routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), spec);
    }

    fn set_bytes(&self, path: &str, body: Vec<u8>) {
        self.set_route(path, ReplySpec::Bytes { status: 200, body });
    }

    fn requests(&self) -> Vec<String> {
        self.shared.requests.lock().unwrap().clone()
    }

    fn count_requests(&self, path: &str) -> usize {
        self.shared
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.as_str() == path)
            .count()
    }

    fn bytes_sent(&self) -> u64 {
        self.shared.bytes_sent.load(Ordering::SeqCst)
    }

    fn active_handlers(&self) -> usize {
        self.shared.active_handlers.load(Ordering::SeqCst)
    }

    fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop();
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_connection(mut stream: TcpStream, shared: Arc<ServerShared>) {
    shared.active_handlers.fetch_add(1, Ordering::SeqCst);
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    'outer: while !shared.stop.load(Ordering::SeqCst) {
        let header_end = loop {
            if shared.stop.load(Ordering::SeqCst) || buf.len() > 32 * 1024 {
                break 'outer;
            }
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos;
            }
            match stream.read(&mut tmp) {
                Ok(0) => break 'outer,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    if buf.is_empty() {
                        continue;
                    }
                    break 'outer;
                }
                Err(_) => break 'outer,
            }
        };

        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        buf.drain(..header_end + 4);
        let first_line = head.lines().next().unwrap_or("");
        let path = first_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_owned();
        shared.requests.lock().unwrap().push(path.clone());

        let spec = shared.routes.lock().unwrap().get(&path).cloned();
        let close_conn = serve_reply(&mut stream, spec, &shared).unwrap_or(true);
        if close_conn {
            break 'outer;
        }
    }
    shared.active_handlers.fetch_sub(1, Ordering::SeqCst);
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn write_headers(
    stream: &mut TcpStream,
    status_line: &str,
    content_len: usize,
    extra: &str,
    shared: &ServerShared,
    keep_alive: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let hdr = format!(
        "HTTP/1.1 {status_line}\r\nContent-Length: {content_len}\r\nContent-Type: application/octet-stream\r\nConnection: {conn}\r\n{extra}\r\n"
    );
    stream.write_all(hdr.as_bytes())?;
    stream.flush()?;
    shared
        .bytes_sent
        .fetch_add(hdr.len() as u64, Ordering::SeqCst);
    Ok(())
}

fn write_chunk(stream: &mut TcpStream, chunk: &[u8], shared: &ServerShared) -> std::io::Result<()> {
    stream.write_all(chunk)?;
    stream.flush()?;
    shared
        .bytes_sent
        .fetch_add(chunk.len() as u64, Ordering::SeqCst);
    Ok(())
}

fn sleep_stoppable(dur: Duration, shared: &ServerShared) -> bool {
    let end = Instant::now() + dur;
    while Instant::now() < end {
        if shared.stop.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(
            Duration::from_millis(15).min(end.saturating_duration_since(Instant::now())),
        );
    }
    !shared.stop.load(Ordering::SeqCst)
}

fn serve_reply(
    stream: &mut TcpStream,
    spec: Option<ReplySpec>,
    shared: &ServerShared,
) -> std::io::Result<bool> {
    match spec {
        None => {
            write_headers(stream, "404 Not Found", 9, "", shared, false)?;
            write_chunk(stream, b"not-found", shared)?;
            Ok(true)
        }
        Some(ReplySpec::Bytes { status, body }) => {
            let line = match status {
                200 => "200 OK",
                404 => "404 Not Found",
                500 => "500 Internal Server Error",
                _ => "200 OK",
            };
            let keep_alive = status == 200;
            write_headers(stream, line, body.len(), "", shared, keep_alive)?;
            if !body.is_empty() {
                write_chunk(stream, &body, shared)?;
            }
            Ok(!keep_alive)
        }
        Some(ReplySpec::Redirect { location }) => {
            let extra = format!("Location: {location}\r\n");
            write_headers(stream, "302 Found", 0, &extra, shared, false)?;
            Ok(true)
        }
        Some(ReplySpec::Drip {
            body,
            chunk_size,
            chunk_delay,
        }) => {
            write_headers(stream, "200 OK", body.len(), "", shared, true)?;
            let mut completed = true;
            for chunk in body.chunks(chunk_size.max(1)) {
                if shared.stop.load(Ordering::SeqCst) {
                    completed = false;
                    break;
                }
                if write_chunk(stream, chunk, shared).is_err() {
                    completed = false;
                    break;
                }
                if !sleep_stoppable(chunk_delay, shared) {
                    completed = false;
                    break;
                }
            }
            Ok(!completed)
        }
        Some(ReplySpec::StalledAfter {
            body,
            chunk_size,
            chunk_delay,
            initial_chunks,
            stall_duration,
        }) => {
            write_headers(stream, "200 OK", body.len(), "", shared, false)?;
            let limit = (chunk_size * initial_chunks).min(body.len());
            for chunk in body[..limit].chunks(chunk_size.max(1)) {
                if !sleep_stoppable(chunk_delay, shared)
                    || write_chunk(stream, chunk, shared).is_err()
                {
                    return Ok(true);
                }
            }
            let _ = sleep_stoppable(stall_duration, shared);
            Ok(true)
        }
    }
}

// ---------------------------------------------------------------------------
// Test asset builders (ModelSpec / RuntimeSpec with static lifetimes)
// ---------------------------------------------------------------------------

fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn leak_urls(urls: impl IntoIterator<Item = String>) -> &'static [&'static str] {
    Box::leak(
        urls.into_iter()
            .map(leak_str)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

fn sha256_hex(bytes: &[u8]) -> &'static str {
    let digest = Sha256::digest(bytes);
    Box::leak(
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .into_boxed_str(),
    )
}

fn zip_bytes(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in entries {
        writer.start_file(*name, opts).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

struct ModelFixture {
    spec: ModelSpec,
    files: Vec<(&'static str, Vec<u8>)>,
}

/// Builds a 4-file model fixture whose URLs point at `{base_url}{url_prefix}/...`.
fn build_model_fixture(
    id: &str,
    base_url: &str,
    url_prefix: &str,
    size_scale: usize,
) -> ModelFixture {
    let id: &'static str = leak_str(id.to_owned());
    let sizes = [1200 * size_scale, 900, 2400 * size_scale, 1100];
    let mut files = Vec::new();
    let mut artifacts = Vec::new();
    for (idx, rel) in REQUIRED_MODEL_FILES.iter().enumerate() {
        let len = sizes[idx].max(64);
        let content: Vec<u8> = (0..len)
            .map(|i| ((i * 31 + idx * 17 + id.len()) % 251) as u8)
            .collect();
        let urls = leak_urls([format!("{base_url}{url_prefix}/{rel}")]);
        artifacts.push(ArtifactSpec {
            relative_path: rel,
            urls,
            expected_size: content.len() as u64,
            sha256: sha256_hex(&content),
        });
        files.push((*rel, content));
    }
    let estimated_bytes = files.iter().map(|(_, c)| c.len() as u64).sum();
    let artifact_slice: &'static [ArtifactSpec] = Box::leak(artifacts.into_boxed_slice());
    ModelFixture {
        spec: ModelSpec {
            id,
            display_name: "Test Local Model",
            description: "loopback test fixture",
            estimated_bytes,
            files: artifact_slice,
        },
        files,
    }
}

impl ModelFixture {
    fn file_bytes(&self, rel: &str) -> Vec<u8> {
        self.files
            .iter()
            .find(|(r, _)| *r == rel)
            .map(|(_, b)| b.clone())
            .expect("fixture file present")
    }

    /// Returns a copy of `spec` with artifact `idx` URLs replaced by `urls`.
    fn with_urls(&self, idx: usize, urls: &'static [&'static str]) -> ModelSpec {
        let mut artifacts = self.spec.files.to_vec();
        artifacts[idx].urls = urls;
        ModelSpec {
            files: Box::leak(artifacts.into_boxed_slice()),
            ..self.spec
        }
    }

    fn write_to_disk(&self, dirs: &OcrStorageDirs) -> PathBuf {
        let dir = dirs.models_dir.join(self.spec.id);
        for (rel, bytes) in &self.files {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, bytes).unwrap();
        }
        fs::write(dir.join("manifest.json"), b"{\"version\":1}").unwrap();
        dir
    }
}

struct RuntimeFixture {
    spec: RuntimeSpec,
    zip: Vec<u8>,
    dll: Vec<u8>,
    providers_dll: Vec<u8>,
}

fn runtime_spec_for_bytes(urls: &'static [&'static str], zip: &[u8]) -> RuntimeSpec {
    RuntimeSpec {
        version: "1.24.4",
        estimated_bytes: zip.len() as u64,
        urls,
        expected_size: zip.len() as u64,
        sha256: sha256_hex(zip),
    }
}

fn build_runtime_fixture(base_url: &str, path: &str) -> RuntimeFixture {
    let dll: Vec<u8> = (0..8192).map(|i| (i % 197) as u8).collect();
    let providers_dll: Vec<u8> = (0..2048).map(|i| (i % 149) as u8).collect();
    let zip = zip_bytes(&[
        (
            "onnxruntime-win-x64-1.24.4/lib/onnxruntime.dll",
            dll.clone(),
        ),
        (
            "onnxruntime-win-x64-1.24.4/lib/onnxruntime_providers_shared.dll",
            providers_dll.clone(),
        ),
        (
            "README.txt",
            b"top-level readme must not be extracted".to_vec(),
        ),
        (
            "onnxruntime-win-x64-1.24.4/README.txt",
            b"nested readme must not be extracted".to_vec(),
        ),
        (
            "onnxruntime-win-x64-1.24.4/lib/README.txt",
            b"lib readme is not a dll".to_vec(),
        ),
    ]);
    let urls = leak_urls([format!("{base_url}{path}")]);
    RuntimeFixture {
        spec: runtime_spec_for_bytes(urls, &zip),
        zip,
        dll,
        providers_dll,
    }
}

fn patterned_bytes(len: usize, modulus: usize) -> Vec<u8> {
    (0..len).map(|i| (i % modulus) as u8).collect()
}

fn drip_reply(body: Vec<u8>, chunk_delay_ms: u64) -> ReplySpec {
    ReplySpec::Drip {
        body,
        chunk_size: 16 * 1024,
        chunk_delay: Duration::from_millis(chunk_delay_ms),
    }
}

/// 64 KiB then 30s of silence — used to test aborting stalled streams.
fn stalled_reply(body: Vec<u8>) -> ReplySpec {
    ReplySpec::StalledAfter {
        body,
        chunk_size: 16 * 1024,
        chunk_delay: Duration::from_millis(5),
        initial_chunks: 4,
        stall_duration: Duration::from_secs(30),
    }
}

fn corrupt(mut bytes: Vec<u8>) -> Vec<u8> {
    for b in &mut bytes {
        *b ^= 0xFF;
    }
    bytes
}

fn test_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn serve_model_files(server: &MockHttpServer, model: &ModelFixture, url_prefix: &str) {
    for (rel, bytes) in &model.files {
        server.set_bytes(&format!("{url_prefix}/{rel}"), bytes.clone());
    }
}

fn serve_model_and_runtime(
    server: &MockHttpServer,
    model: &ModelFixture,
    url_prefix: &str,
    rt: &RuntimeFixture,
    rt_path: &str,
) {
    server.set_bytes(rt_path, rt.zip.clone());
    serve_model_files(server, model, url_prefix);
}

fn make_manager(
    root: &TempRoot,
    models: Vec<ModelSpec>,
    runtime: RuntimeSpec,
    allow_loopback_http: bool,
) -> OcrManager {
    let mgr = OcrManager::new(Arc::new(DummySystemOcr), root.dirs());
    mgr.configure_downloader(models, runtime, allow_loopback_http);
    mgr
}

fn model_status(mgr: &OcrManager, id: &str) -> OcrEngineStatus {
    mgr.list_engines()
        .into_iter()
        .find(|e| e.id == id)
        .unwrap_or_else(|| panic!("model {id} not listed"))
        .status
}

fn missing_status(required_bytes: u64) -> OcrEngineStatus {
    OcrEngineStatus::MissingModel { required_bytes }
}

fn is_downloading(mgr: &OcrManager, id: &str) -> bool {
    matches!(model_status(mgr, id), OcrEngineStatus::Downloading { .. })
}

fn poll_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    cond()
}

fn temp_dir_entries(dirs: &OcrStorageDirs) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(&dirs.temp_dir) else {
        return Vec::new();
    };
    rd.flatten().map(|e| e.path()).collect()
}

fn assert_no_part_files(dir: &Path) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        assert!(
            !p.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .ends_with(".part"),
            "leftover .part file: {p:?}"
        );
        if p.is_dir() {
            assert_no_part_files(&p);
        }
    }
}

fn list_relative_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        if !dir.exists() {
            return;
        }
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.push(
                    p.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn wait_download_idle_and_temp_clean(mgr: &OcrManager, id: &str, dirs: &OcrStorageDirs) -> bool {
    poll_until(Duration::from_secs(15), || {
        !is_downloading(mgr, id) && temp_dir_entries(dirs).is_empty()
    })
}

fn start_and_wait_ready(mgr: &OcrManager, id: &str, server: &MockHttpServer) {
    mgr.start_model_download(id).unwrap();
    assert!(
        poll_until(Duration::from_secs(20), || model_status(mgr, id)
            == OcrEngineStatus::Ready),
        "download did not reach Ready: {:?}; requests={:?}",
        model_status(mgr, id),
        server.requests()
    );
}

/// Loopback server + temp storage + one served model/runtime fixture for standard setups.
struct Env {
    server: MockHttpServer,
    root: TempRoot,
    dirs: OcrStorageDirs,
    model: ModelFixture,
    rt: RuntimeFixture,
}

impl Env {
    fn new(id: &str, prefix: &str, rt_path: &str, scale: usize) -> Self {
        let server = MockHttpServer::start();
        let model = build_model_fixture(id, &server.base_url(), prefix, scale);
        let rt = build_runtime_fixture(&server.base_url(), rt_path);
        serve_model_and_runtime(&server, &model, prefix, &rt, rt_path);
        let root = TempRoot::new();
        let dirs = root.dirs();
        Self {
            server,
            root,
            dirs,
            model,
            rt,
        }
    }

    fn manager(&self, models: Vec<ModelSpec>, rt: RuntimeSpec) -> OcrManager {
        make_manager(&self.root, models, rt, true)
    }

    fn default_manager(&self) -> OcrManager {
        self.manager(vec![self.model.spec], self.rt.spec)
    }

    fn assert_clean_temp_and_no_parts(&self) {
        assert!(
            temp_dir_entries(&self.dirs).is_empty(),
            "temp leftovers: {:?}",
            temp_dir_entries(&self.dirs)
        );
        assert_no_part_files(self.root.path());
    }

    /// Starts `id` and asserts it settles with clean temp dir and NO committed model files.
    fn assert_model_download_fails_clean(&self, mgr: &OcrManager, id: &str) {
        mgr.start_model_download(id).unwrap();
        assert!(
            wait_download_idle_and_temp_clean(mgr, id, &self.dirs),
            "download job did not settle with clean temp dir"
        );
        assert!(
            !self.dirs.models_dir.join(id).exists(),
            "failed download must not commit partial model dir"
        );
        self.assert_clean_temp_and_no_parts();
    }
}

// ---------------------------------------------------------------------------
// 1. URL validation & redirect security
// ---------------------------------------------------------------------------

#[test]
fn validate_download_url_official_allowlist_and_rejections() {
    let loopback_urls = [
        "http://127.0.0.1:12345/x",
        "http://localhost:12345/x",
        "http://[::1]:12345/x",
    ];
    // (allow_loopback_http, expected_ok, cases)
    let table: [(bool, bool, &[&str]); 5] = [
        (
            false,
            true,
            &[
                "https://modelscope.cn/models/PaddlePaddle/x/resolve/master/inference.onnx",
                "https://www.modelscope.cn/models/x",
                "https://MODELSCOPE.CN./models/x",
                "https://huggingface.co/PaddlePaddle/x/resolve/abc/inference.onnx",
                "https://cdn-lfs.huggingface.co/repos/ab/cd",
                "https://hf.co/x/resolve/main/y",
                "https://github.com/microsoft/onnxruntime/releases/download/v1.24.4/a.zip",
                "https://objects.githubusercontent.com/github-production-release-asset/a",
                "https://release-assets.githubusercontent.com/github-production-release-asset/a",
                "https://modelscope.oss-cn-beijing.aliyuncs.com/models/a.zip",
                "https://modelscope.cn:443/a",
            ],
        ),
        (
            false,
            false,
            &[
                "http://modelscope.cn/models/x",
                "http://127.0.0.1:8080/x",
                "http://localhost:8080/x",
                "https://127.0.0.1/x",
                "https://evil.example.com/x",
                "https://modelscope.cn.evil.com/x",
                "https://fakehuggingface.co/x",
                "https://modelscope.cn:8443/x",
                "https://user:pass@modelscope.cn/x",
                "https://user@modelscope.cn/x",
                "ftp://modelscope.cn/x",
                "file:///C:/models/x",
                "data:application/octet-stream;base64,AAAA",
                "",
                "   ",
                "https://modelscope.cn/a\r\nX-Evil: 1",
                "not a url",
            ],
        ),
        // Loopback HTTP opt-in opens loopback HTTP only, and only when explicitly enabled.
        (true, true, &loopback_urls),
        (false, false, &loopback_urls),
        (
            true,
            false,
            &[
                "http://192.0.2.10/x",
                "http://modelscope.cn/x",
                "http://user:pass@127.0.0.1:1234/x",
                "https://evil.example.com/x",
            ],
        ),
    ];
    for (allow_loopback, expected_ok, urls) in table {
        for u in urls {
            let res = validate_download_url(u, allow_loopback);
            assert_eq!(
                res.is_ok(),
                expected_ok,
                "validate_download_url({u:?}, {allow_loopback}) mismatch: {res:?}"
            );
        }
    }
}

#[test]
fn redirects_to_http_or_non_allowlisted_hosts_are_blocked() {
    let server = MockHttpServer::start();
    let payload = b"redirect-payload".to_vec();
    server.set_bytes("/payload.bin", payload.clone());
    for (path, location) in [
        ("/redir-loopback", server.url("/payload.bin")),
        (
            "/redir-http-public",
            "http://modelscope.cn/should-never-be-fetched".into(),
        ),
        (
            "/redir-external",
            "https://evil.example.com/should-never-be-fetched".into(),
        ),
        ("/redir-auth", "https://user:pass@modelscope.cn/auth".into()),
        ("/redir-loop-self", server.url("/redir-loop-self")),
    ] {
        server.set_route(path, ReplySpec::Redirect { location });
    }

    let rt = test_rt();
    let client = build_http_client(true).unwrap();
    let root = TempRoot::new();
    let cancel = AtomicBool::new(false);

    let run_one = |url: &str, dest_name: &str| {
        let dest = root.path().join(dest_name);
        let urls = leak_urls([url.to_owned()]);
        let spec = ArtifactSpec {
            relative_path: "model.bin",
            urls,
            expected_size: payload.len() as u64,
            sha256: sha256_hex(&payload),
        };
        let res = rt.block_on(download_artifact_with_fallback(
            &client,
            &spec,
            &dest,
            true,
            &cancel,
            &|_| {},
        ));
        (res, dest)
    };

    // Allowed loopback redirect succeeds when allow_loopback_http = true.
    // Retry transient Windows loopback socket hiccups (not assertion failures) up to 3 attempts.
    let mut ok_res = run_one(&server.url("/redir-loopback"), "ok").0;
    for _ in 1..3 {
        if !matches!(ok_res, Err(DownloadError::Network(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        ok_res = run_one(&server.url("/redir-loopback"), "ok").0;
    }
    assert!(
        ok_res.is_ok(),
        "loopback redirect should succeed: {ok_res:?}"
    );
    assert_eq!(fs::read(root.path().join("ok/model.bin")).unwrap(), payload);

    // Unsafe redirects must all fail and never write destination files or leave .part files.
    for (path, label) in [
        ("/redir-http-public", "http-public"),
        ("/redir-external", "external"),
        ("/redir-auth", "auth"),
        ("/redir-loop-self", "loop"),
    ] {
        let (res, dest) = run_one(&server.url(path), label);
        assert!(res.is_err(), "redirect {path} must be blocked: {res:?}");
        assert!(
            !dest.join("model.bin").exists(),
            "partial file must not be committed"
        );
        assert_no_part_files(&dest);
    }
    // Redirect loop capped at MAX_REDIRECTS (8), not unlimited.
    assert!(
        server.count_requests("/redir-loop-self") <= 9,
        "redirect loop not bounded: {:?}",
        server.requests()
    );
}

// ---------------------------------------------------------------------------
// 2. Full end-to-end happy path with status subscriptions & idempotent start
// ---------------------------------------------------------------------------

#[test]
fn full_download_success_extracts_only_dlls_and_streams_progress() {
    assert!(!ort_runtime_initialized());
    let env = Env::new("local-model-a", "/m", "/runtime.zip", 8);
    // Give one model artifact a drip so download lasts ~200ms and Downloading is observable.
    let model = ModelFixture {
        spec: env
            .model
            .with_urls(0, leak_urls([env.server.url("/drip-artifact")])),
        files: env.model.files.clone(),
    };
    let content = model.files[0].1.clone();
    env.server
        .set_route("/drip-artifact", drip_reply(content, 25));
    let expected_total = model.files.iter().map(|(_, b)| b.len() as u64).sum::<u64>();
    assert_eq!(expected_total, model.spec.estimated_bytes);
    let rt_fx = &env.rt;

    let mgr = Arc::new(env.manager(vec![model.spec], rt_fx.spec));

    // Subscriber calls list_engines() reentrantly inside callback to verify lock safety and record states.
    let observed: Arc<Mutex<Vec<OcrEngineStatus>>> = Arc::new(Mutex::new(Vec::new()));
    let mgr_weak = Arc::downgrade(&mgr);
    let _sub = mgr
        .subscribe_status({
            let observed = Arc::clone(&observed);
            Arc::new(move || {
                if let Some(m) = mgr_weak.upgrade() {
                    observed
                        .lock()
                        .unwrap()
                        .push(model_status(&m, "local-model-a"));
                }
            })
        })
        .unwrap();

    let job_total = model.spec.estimated_bytes + rt_fx.spec.estimated_bytes;
    assert_eq!(model_status(&mgr, model.spec.id), missing_status(job_total));

    mgr.start_model_download(model.spec.id).unwrap();
    // Immediate duplicate calls must be idempotent (no extra concurrent download).
    mgr.start_model_download(model.spec.id).unwrap();
    assert!(
        poll_until(Duration::from_secs(20), || model_status(
            &mgr,
            model.spec.id
        ) == OcrEngineStatus::Ready),
        "download did not reach Ready: {:?}",
        model_status(&mgr, model.spec.id)
    );
    mgr.start_model_download(model.spec.id).unwrap(); // already installed -> no-op Ok
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        env.server.count_requests("/runtime.zip"),
        1,
        "runtime zip fetched once"
    );
    assert_eq!(
        env.server.count_requests("/drip-artifact"),
        1,
        "model file fetched once despite repeated start_model_download"
    );

    // Runtime extracted into runtime/onnxruntime/<version>/ with ONLY the DLLs + manifest.
    let install_dir = runtime_install_dir(&env.dirs.runtime_dir, &rt_fx.spec);
    assert_eq!(
        list_relative_files(&install_dir),
        vec![
            "onnxruntime.dll".to_string(),
            "onnxruntime_providers_shared.dll".to_string(),
            "runtime-manifest.json".to_string(),
        ]
    );
    assert_eq!(
        fs::read(install_dir.join("onnxruntime.dll")).unwrap(),
        rt_fx.dll
    );
    assert_eq!(
        fs::read(install_dir.join("onnxruntime_providers_shared.dll")).unwrap(),
        rt_fx.providers_dll
    );
    assert!(is_runtime_ready(&env.dirs.runtime_dir, &rt_fx.spec));
    assert!(verify_runtime_integrity(&env.dirs.runtime_dir, &rt_fx.spec));
    assert!(
        !list_relative_files(&env.dirs.runtime_dir)
            .iter()
            .any(|f| f.ends_with("README.txt"))
    );

    // Model directory contains exactly the 4 required files + manifest.json.
    let model_dir = env.dirs.models_dir.join(model.spec.id);
    let mut expected_model_files: Vec<String> = REQUIRED_MODEL_FILES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    expected_model_files.push("manifest.json".into());
    expected_model_files.sort();
    assert_eq!(list_relative_files(&model_dir), expected_model_files);
    for (rel, expected) in &model.files {
        assert_eq!(&fs::read(model_dir.join(rel)).unwrap(), expected);
    }
    let manifest_json: serde_json::Value =
        serde_json::from_slice(&fs::read(model_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest_json["files"].as_array().unwrap().len(), 4);
    env.assert_clean_temp_and_no_parts();

    // Progress notifications recorded: saw Downloading with expected total_bytes, monotonic bytes.
    let snaps = observed.lock().unwrap();
    assert!(snaps.len() >= 2, "expected status notifications: {snaps:?}");
    let downloading_totals: Vec<u64> = snaps
        .iter()
        .filter_map(|s| match s {
            OcrEngineStatus::Downloading { total_bytes, .. } => Some(*total_bytes),
            _ => None,
        })
        .collect();
    assert!(
        !downloading_totals.is_empty(),
        "never observed Downloading status"
    );
    for t in &downloading_totals {
        assert_eq!(
            *t, job_total,
            "initial total_bytes should include model + runtime"
        );
    }
    let mut prev_dl = 0u64;
    for s in snaps.iter() {
        if let OcrEngineStatus::Downloading {
            downloaded_bytes, ..
        } = s
        {
            assert!(*downloaded_bytes >= prev_dl, "downloaded_bytes regressed");
            prev_dl = *downloaded_bytes;
        }
    }
    assert!(
        !ort_runtime_initialized(),
        "download must not load onnxruntime.dll"
    );
}

// ---------------------------------------------------------------------------
// 3. Dual-source failover & integrity failure cleanup
// ---------------------------------------------------------------------------

#[test]
fn dual_source_failover_handles_404_tampered_sha_and_unsafe_redirect() {
    let env = Env::new("local-failover", "/primary-m", "/rt-primary.zip", 2);
    let (server, model, rt_fx) = (&env.server, &env.model, &env.rt);

    // Give every model artifact a primary + fallback mirror URL.
    let mut artifacts: Vec<ArtifactSpec> = model.spec.files.to_vec();
    for (idx, art) in artifacts.iter_mut().enumerate() {
        let primary_url = server.url(&format!("/primary-m/{}", model.files[idx].0));
        let fallback_url = server.url(&format!("/fallback-m/{}", model.files[idx].0));
        assert_eq!(art.urls[0], primary_url);
        art.urls = leak_urls([primary_url, fallback_url]);
    }
    let model_spec = ModelSpec {
        files: Box::leak(artifacts.into_boxed_slice()),
        ..model.spec
    };

    // Runtime primary 404, fallback valid.
    server.set_route(
        "/rt-primary.zip",
        ReplySpec::Bytes {
            status: 404,
            body: b"404".to_vec(),
        },
    );
    server.set_bytes("/rt-fallback.zip", rt_fx.zip.clone());
    let rt_spec = RuntimeSpec {
        urls: leak_urls([
            server.url("/rt-primary.zip"),
            server.url("/rt-fallback.zip"),
        ]),
        ..rt_fx.spec
    };

    // 1) Artifact 0 primary 404 -> fallback valid bytes.
    // 2) Artifact 1 primary same-size corrupted bytes (SHA mismatch) -> fallback.
    // 3) Artifact 2 primary 302 to untrusted host -> blocked -> fallback.
    // 4) Artifact 3 primary serves good bytes directly (and fallback still registered).
    let p = |rel: &str| format!("/primary-m/{rel}");
    let f = |rel: &str| format!("/fallback-m/{rel}");
    server.set_route(
        &p(REQUIRED_MODEL_FILES[0]),
        ReplySpec::Bytes {
            status: 404,
            body: b"missing".to_vec(),
        },
    );
    server.set_bytes(
        &f(REQUIRED_MODEL_FILES[0]),
        model.file_bytes(REQUIRED_MODEL_FILES[0]),
    );
    server.set_bytes(
        &p(REQUIRED_MODEL_FILES[1]),
        corrupt(model.file_bytes(REQUIRED_MODEL_FILES[1])),
    );
    server.set_bytes(
        &f(REQUIRED_MODEL_FILES[1]),
        model.file_bytes(REQUIRED_MODEL_FILES[1]),
    );
    server.set_route(
        &p(REQUIRED_MODEL_FILES[2]),
        ReplySpec::Redirect {
            location: "https://evil.example.com/never-fetch".into(),
        },
    );
    server.set_bytes(
        &f(REQUIRED_MODEL_FILES[2]),
        model.file_bytes(REQUIRED_MODEL_FILES[2]),
    );
    for rel in REQUIRED_MODEL_FILES {
        server.set_bytes(&f(rel), model.file_bytes(rel));
    }
    server.set_bytes(
        &p(REQUIRED_MODEL_FILES[3]),
        model.file_bytes(REQUIRED_MODEL_FILES[3]),
    );

    let mgr = env.manager(vec![model_spec], rt_spec);
    start_and_wait_ready(&mgr, model.spec.id, server);

    assert_eq!(server.count_requests("/rt-primary.zip"), 1);
    assert_eq!(server.count_requests("/rt-fallback.zip"), 1);
    for rel in REQUIRED_MODEL_FILES {
        assert_eq!(
            fs::read(env.dirs.models_dir.join(model.spec.id).join(rel)).unwrap(),
            model.file_bytes(rel),
            "committed bytes for {rel} must come from verified mirror"
        );
    }
    assert!(temp_dir_entries(&env.dirs).is_empty());
}

#[test]
fn integrity_failure_on_all_mirrors_leaves_no_partial_model_files() {
    // Case A: model file fails on both mirrors after a valid runtime was committed.
    {
        let env = Env::new("local-integrity-a", "/m", "/rt.zip", 1);
        let server = &env.server;
        let good_len = env.model.files[2].1.len();
        server.set_bytes("/m-bad-a", vec![0xAAu8; good_len]);
        server.set_bytes("/m-bad-b", vec![0xBBu8; good_len]);
        let model_spec = env.model.with_urls(
            2,
            leak_urls([server.url("/m-bad-a"), server.url("/m-bad-b")]),
        );

        let mgr = env.manager(vec![model_spec], env.rt.spec);
        env.assert_model_download_fails_clean(&mgr, model_spec.id);
        assert_eq!(
            server.count_requests("/m-bad-a"),
            1,
            "requests seen by server: {:?}",
            server.requests()
        );
        assert_eq!(server.count_requests("/m-bad-b"), 1);
        // Shared runtime succeeded and is intact; model MissingModel only needs model bytes.
        assert!(is_runtime_ready(&env.dirs.runtime_dir, &env.rt.spec));
        assert_eq!(
            model_status(&mgr, model_spec.id),
            missing_status(model_spec.estimated_bytes)
        );
    }

    // Case B: server declares larger Content-Length than expected_size -> rejected before writing body.
    {
        let env = Env::new("local-integrity-b", "/m", "/rt.zip", 1);
        let server = &env.server;
        let oversized_len = env.model.spec.files[0].expected_size as usize + 500;
        server.set_bytes("/oversized.bin", vec![1u8; oversized_len]);
        let model_spec = env
            .model
            .with_urls(0, leak_urls([server.url("/oversized.bin")]));

        let mgr = env.manager(vec![model_spec], env.rt.spec);
        env.assert_model_download_fails_clean(&mgr, model_spec.id);
        assert!(matches!(
            model_status(&mgr, model_spec.id),
            OcrEngineStatus::MissingModel { .. }
        ));
    }

    // Case C: runtime archive itself tampered on all mirrors -> runtime not committed, model untouched.
    {
        let env = Env::new("local-integrity-c", "/m", "/rt-bad-a.zip", 1);
        let mut tampered_zip = env.rt.zip.clone();
        let last = tampered_zip.len() - 1;
        tampered_zip[last] ^= 0x5A;
        env.server.set_bytes("/rt-bad-a.zip", tampered_zip.clone());
        env.server.set_bytes("/rt-bad-b.zip", tampered_zip);
        let rt_spec = RuntimeSpec {
            urls: leak_urls([
                env.server.url("/rt-bad-a.zip"),
                env.server.url("/rt-bad-b.zip"),
            ]),
            ..env.rt.spec
        };

        let mgr = env.manager(vec![env.model.spec], rt_spec);
        env.assert_model_download_fails_clean(&mgr, env.model.spec.id);
        assert!(!is_runtime_ready(&env.dirs.runtime_dir, &rt_spec));
        assert_eq!(
            model_status(&mgr, env.model.spec.id),
            missing_status(env.model.spec.estimated_bytes + rt_spec.estimated_bytes)
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Zip-Slip protection
// ---------------------------------------------------------------------------

#[test]
fn extract_runtime_zip_rejects_zip_slip_entries() {
    for evil in [
        "../evil.dll",
        "C:\\evil.dll",
        "/evil_abs.dll",
        "../lib/onnxruntime.dll",
    ] {
        let root = TempRoot::new();
        let zip = zip_bytes(&[
            (
                "onnxruntime-win-x64-1.24.4/lib/onnxruntime.dll",
                vec![0x11u8; 1024],
            ),
            (evil, vec![0x42u8; 512]),
        ]);
        // Sanity: archive really stores a traversal / absolute entry.
        let mut ar = zip::ZipArchive::new(std::io::Cursor::new(zip.clone())).unwrap();
        let names: Vec<String> = (0..ar.len())
            .map(|i| ar.by_index(i).unwrap().name().to_owned())
            .collect();
        assert!(
            names
                .iter()
                .any(|n| n.contains("..") || n.starts_with('/') || n.contains('\\')),
            "zip must contain raw unsafe entry, got {names:?}"
        );

        let zip_path = root.path().join("evil.zip");
        fs::write(&zip_path, &zip).unwrap();
        let staging = root.path().join("staging");
        let fx = build_runtime_fixture("", "/unused");
        let res = extract_runtime_zip(&zip_path, &staging, &fx.spec);
        assert!(
            matches!(res, Err(DownloadError::Archive(_))),
            "zip-slip entry {evil:?} must be rejected: {res:?}"
        );
        // Nothing escaped outside `staging` directory.
        assert!(!root.path().join("evil.dll").exists());
        assert!(!root.path().join("lib/onnxruntime.dll").exists());
        assert!(!Path::new("C:\\evil.dll").exists());
        assert!(!Path::new("/evil_abs.dll").exists());
    }
}

#[test]
fn malicious_runtime_zip_via_download_never_writes_outside_runtime_dir() {
    let env = Env::new("local-zipslip", "/m", "/rt-evil.zip", 1);
    let evil_zip = zip_bytes(&[
        (
            "onnxruntime-win-x64-1.24.4/lib/onnxruntime.dll",
            vec![0x33u8; 2048],
        ),
        ("../evil.dll", vec![0x44u8; 2048]),
        ("C:\\evil_c_drive.dll", vec![0x55u8; 2048]),
    ]);
    let rt_spec = runtime_spec_for_bytes(leak_urls([env.server.url("/rt-evil.zip")]), &evil_zip);
    env.server.set_bytes("/rt-evil.zip", evil_zip);

    let mgr = env.manager(vec![env.model.spec], rt_spec);
    env.assert_model_download_fails_clean(&mgr, env.model.spec.id);

    assert!(!is_runtime_ready(&env.dirs.runtime_dir, &rt_spec));
    // No file named evil.dll / evil_c_drive.dll anywhere under our test root or system temp parent.
    for f in list_relative_files(env.root.path()) {
        assert!(!f.contains("evil"), "unexpected evil file extracted: {f}");
    }
    assert!(
        !env.dirs
            .runtime_dir
            .parent()
            .unwrap()
            .join("evil.dll")
            .exists()
    );
    assert!(!Path::new("C:\\evil_c_drive.dll").exists());
}

// ---------------------------------------------------------------------------
// 5. Cancellation (no fallback, fast abort, clean state)
// ---------------------------------------------------------------------------

#[test]
fn download_artifact_cancel_on_slow_stream_does_not_fall_back() {
    let server = MockHttpServer::start();
    let total = patterned_bytes(4 * 1024 * 1024, 239);
    // Slow trickle that would take ~15s if uncancelled.
    server.set_route("/slow", drip_reply(total.clone(), 60));
    server.set_bytes("/fallback-slow", total.clone());

    let art = ArtifactSpec {
        relative_path: "sub/file.bin",
        urls: leak_urls([server.url("/slow"), server.url("/fallback-slow")]),
        expected_size: total.len() as u64,
        sha256: sha256_hex(&total),
    };
    let client = build_http_client(true).unwrap();
    let root = TempRoot::new();
    let cancel = Arc::new(AtomicBool::new(false));

    let start = Instant::now();
    let cancel_for_thread = Arc::clone(&cancel);
    let shared_for_thread = Arc::clone(&server.shared);
    let canceller = std::thread::spawn(move || {
        poll_until(Duration::from_secs(5), || {
            shared_for_thread.bytes_sent.load(Ordering::SeqCst) > 64 * 1024
        });
        cancel_for_thread.store(true, Ordering::SeqCst);
    });
    let dest = root.path().join("dest");
    let res = test_rt().block_on(download_artifact_with_fallback(
        &client,
        &art,
        &dest,
        true,
        &cancel,
        &|_| {},
    ));
    let elapsed = start.elapsed();
    let _ = canceller.join();

    assert!(
        matches!(res, Err(DownloadError::Cancelled)),
        "expected DownloadError::Cancelled, got {res:?} (elapsed {elapsed:?}, requests {:?})",
        server.requests()
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cancel took too long: {elapsed:?}"
    );
    assert_eq!(server.count_requests("/slow"), 1);
    assert_eq!(
        server.count_requests("/fallback-slow"),
        0,
        "cancelled download must NOT fall back to mirror"
    );
    assert_no_part_files(&dest);
    assert!(
        list_relative_files(&dest).is_empty(),
        "no file committed on cancel"
    );
}

#[test]
fn manager_cancel_on_trickling_download_restores_missing_and_cleans_up() {
    let env = Env::new("local-cancel", "/m", "/unused-rt.zip", 1);
    // Large slow runtime zip (4 MB, trickled ~20s) so cancellation always happens mid-runtime.
    let slow_zip = patterned_bytes(4 * 1024 * 1024, 251);
    env.server
        .set_route("/slow-rt.zip", drip_reply(slow_zip.clone(), 80));
    env.server.set_bytes("/fallback-rt.zip", slow_zip.clone());
    let rt_spec = runtime_spec_for_bytes(
        leak_urls([
            env.server.url("/slow-rt.zip"),
            env.server.url("/fallback-rt.zip"),
        ]),
        &slow_zip,
    );

    let mgr = env.manager(vec![env.model.spec], rt_spec);
    mgr.start_model_download(env.model.spec.id).unwrap();
    assert!(poll_until(Duration::from_secs(5), || {
        is_downloading(&mgr, env.model.spec.id) && env.server.bytes_sent() > 64 * 1024
    }));

    let start = Instant::now();
    mgr.cancel_model_download(env.model.spec.id).unwrap();
    let cleaned = wait_download_idle_and_temp_clean(&mgr, env.model.spec.id, &env.dirs);
    let elapsed = start.elapsed();

    assert!(cleaned, "cancelled job did not clean temp dir in time");
    assert!(
        elapsed < Duration::from_secs(5),
        "cancel too slow: {elapsed:?}"
    );
    assert_eq!(
        env.server.count_requests("/fallback-rt.zip"),
        0,
        "cancellation must not fall back to backup URL"
    );
    assert!(!is_runtime_ready(&env.dirs.runtime_dir, &rt_spec));
    assert!(!env.dirs.models_dir.join(env.model.spec.id).exists());
    assert_no_part_files(env.root.path());
    assert_eq!(
        model_status(&mgr, env.model.spec.id),
        missing_status(env.model.spec.estimated_bytes + rt_spec.estimated_bytes)
    );
}

#[test]
fn manager_cancel_on_stalled_response_aborts_promptly() {
    let env = Env::new("local-cancel-stall", "/m", "/unused-rt.zip", 1);
    let big_rt = patterned_bytes(4 * 1024 * 1024, 251);
    env.server
        .set_route("/stalled-rt.zip", stalled_reply(big_rt.clone()));
    env.server
        .set_bytes("/stalled-fallback-rt.zip", big_rt.clone());
    let rt_spec = runtime_spec_for_bytes(
        leak_urls([
            env.server.url("/stalled-rt.zip"),
            env.server.url("/stalled-fallback-rt.zip"),
        ]),
        &big_rt,
    );

    let mgr = env.manager(vec![env.model.spec], rt_spec);
    mgr.start_model_download(env.model.spec.id).unwrap();
    assert!(poll_until(Duration::from_secs(5), || {
        is_downloading(&mgr, env.model.spec.id) && env.server.bytes_sent() >= 65_536
    }));

    let start = Instant::now();
    mgr.cancel_model_download(env.model.spec.id).unwrap();
    // Give a generous 5s grace window for a stalled stream to be interrupted.
    let aborted = poll_until(Duration::from_secs(5), || {
        !is_downloading(&mgr, env.model.spec.id)
    });
    let elapsed = start.elapsed();

    if !aborted {
        // Unblock server sockets so background threads clean up before test exits.
        env.server.stop();
        let _ = wait_download_idle_and_temp_clean(&mgr, env.model.spec.id, &env.dirs);
        poll_until(Duration::from_secs(3), || env.server.active_handlers() == 0);
    }

    assert!(
        aborted,
        "cancel_model_download did not abort stalled HTTP response within 5s (elapsed {elapsed:.2?}); \
         cancellation flag is not interrupting pending reqwest stream read (read_timeout is 60s)"
    );
    assert!(poll_until(Duration::from_secs(5), || temp_dir_entries(
        &env.dirs
    )
    .is_empty()));
    assert_eq!(env.server.count_requests("/stalled-fallback-rt.zip"), 0);
    assert!(!is_runtime_ready(&env.dirs.runtime_dir, &rt_spec));
    assert!(!env.dirs.models_dir.join(env.model.spec.id).exists());
    assert_no_part_files(env.root.path());
    assert!(matches!(
        model_status(&mgr, env.model.spec.id),
        OcrEngineStatus::MissingModel { .. }
    ));
}

// ---------------------------------------------------------------------------
// 6. Shared runtime reuse, delete_model preservation, and runtime repair
// ---------------------------------------------------------------------------

#[test]
fn shared_runtime_reused_across_models_and_kept_on_delete_model() {
    let env = Env::new("local-model-a", "/a", "/shared-runtime.zip", 2);
    let (server, dirs, model_a, rt_fx) = (&env.server, &env.dirs, &env.model, &env.rt);
    let model_b = build_model_fixture("local-model-b", &server.base_url(), "/b", 2);
    serve_model_files(server, &model_b, "/b");

    let mgr = env.manager(vec![model_a.spec, model_b.spec], rt_fx.spec);

    // Initially includes runtime bytes; once runtime is installed, B needs model-only bytes.
    assert_eq!(
        model_status(&mgr, model_a.spec.id),
        missing_status(model_a.spec.estimated_bytes + rt_fx.spec.estimated_bytes)
    );

    start_and_wait_ready(&mgr, model_a.spec.id, server);
    assert_eq!(server.count_requests("/shared-runtime.zip"), 1);
    assert_eq!(
        model_status(&mgr, model_b.spec.id),
        missing_status(model_b.spec.estimated_bytes)
    );

    // Download B: must NOT fetch runtime zip again, and must NOT re-download A's files.
    let count_a = || {
        server
            .requests()
            .iter()
            .filter(|p| p.starts_with("/a/"))
            .count()
    };
    let a_requests_before_b = count_a();
    start_and_wait_ready(&mgr, model_b.spec.id, server);
    assert_eq!(
        server.count_requests("/shared-runtime.zip"),
        1,
        "runtime zip must not be re-downloaded for second model"
    );
    assert_eq!(
        count_a(),
        a_requests_before_b,
        "model A files untouched by B download"
    );

    // Delete model A: A's dir removed and status MissingModel (model-only bytes), runtime & B intact.
    mgr.delete_model(model_a.spec.id).unwrap();
    assert!(!dirs.models_dir.join(model_a.spec.id).exists());
    assert_eq!(
        model_status(&mgr, model_a.spec.id),
        missing_status(model_a.spec.estimated_bytes)
    );
    assert_eq!(model_status(&mgr, model_b.spec.id), OcrEngineStatus::Ready);
    assert!(is_runtime_ready(&dirs.runtime_dir, &rt_fx.spec));
    let install_dir = runtime_install_dir(&dirs.runtime_dir, &rt_fx.spec);
    assert_eq!(
        fs::read(install_dir.join("onnxruntime.dll")).unwrap(),
        rt_fx.dll
    );
    for (rel, bytes) in &model_b.files {
        assert_eq!(
            fs::read(dirs.models_dir.join(model_b.spec.id).join(rel)).unwrap(),
            *bytes
        );
    }
    assert!(!ort_runtime_initialized());
}

#[test]
fn start_download_repairs_missing_runtime_when_model_files_already_present() {
    let env = Env::new("local-repair-rt", "/m", "/repair-rt.zip", 1);
    let (server, dirs, model, rt_fx) = (&env.server, &env.dirs, &env.model, &env.rt);

    // Model files + manifest are already fully on disk, but shared runtime is missing/corrupt.
    let model_dir = model.write_to_disk(dirs);
    let mgr = env.default_manager();
    assert!(!is_runtime_ready(&dirs.runtime_dir, &rt_fx.spec));

    mgr.start_model_download(model.spec.id).unwrap();
    let repaired = poll_until(Duration::from_secs(10), || {
        is_runtime_ready(&dirs.runtime_dir, &rt_fx.spec) && !is_downloading(&mgr, model.spec.id)
    });
    assert!(
        repaired,
        "start_model_download returned without installing missing ONNX Runtime: \
         is_runtime_ready={} runtime_zip_requests={} status={:?}",
        is_runtime_ready(&dirs.runtime_dir, &rt_fx.spec),
        server.count_requests("/repair-rt.zip"),
        model_status(&mgr, model.spec.id)
    );
    assert_eq!(server.count_requests("/repair-rt.zip"), 1);
    // Runtime-only repair must not re-download already verified model files.
    let model_file_requests = server
        .requests()
        .iter()
        .filter(|p| p.starts_with("/m/"))
        .count();
    assert_eq!(
        model_file_requests, 0,
        "runtime repair must skip already-verified model files"
    );
    for (rel, bytes) in &model.files {
        assert_eq!(&fs::read(model_dir.join(rel)).unwrap(), bytes);
    }
    assert_eq!(model_status(&mgr, model.spec.id), OcrEngineStatus::Ready);
}

#[test]
fn corrupted_runtime_hash_required_bytes_matches_download_total() {
    let env = Env::new("local-hash-a", "/a", "/hash-rt.zip", 1);
    let (server, dirs, model_a, rt_fx) = (&env.server, &env.dirs, &env.model, &env.rt);
    let model_b = build_model_fixture("local-hash-b", &server.base_url(), "/b", 1);
    serve_model_files(server, &model_b, "/b");

    let mgr = Arc::new(env.manager(vec![model_a.spec, model_b.spec], rt_fx.spec));

    // Install model A + shared runtime through the real downloader so runtime-manifest.json has hashes.
    start_and_wait_ready(&mgr, model_a.spec.id, server);
    assert!(verify_runtime_integrity(&dirs.runtime_dir, &rt_fx.spec));
    let dll_path = runtime_install_dir(&dirs.runtime_dir, &rt_fx.spec).join("onnxruntime.dll");
    let orig_dll = fs::read(&dll_path).unwrap();

    // Corrupt on-disk DLL bytes (same length) so `is_runtime_ready` (existence) stays true
    // while `verify_runtime_integrity` (hash) is false.
    fs::write(&dll_path, corrupt(orig_dll.clone())).unwrap();
    assert!(is_runtime_ready(&dirs.runtime_dir, &rt_fx.spec));
    assert!(!verify_runtime_integrity(&dirs.runtime_dir, &rt_fx.spec));

    // What download size is advertised to the user before starting model B?
    let pre_required_bytes = match model_status(&mgr, model_b.spec.id) {
        OcrEngineStatus::MissingModel { required_bytes } => required_bytes,
        other => panic!("expected MissingModel for B, got {other:?}"),
    };

    // Capture the first Downloading total_bytes reported once download starts.
    let seen_totals: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let mgr_weak = Arc::downgrade(&mgr);
    let _sub = mgr
        .subscribe_status({
            let seen_totals = Arc::clone(&seen_totals);
            Arc::new(move || {
                if let Some(m) = mgr_weak.upgrade()
                    && let OcrEngineStatus::Downloading { total_bytes, .. } =
                        model_status(&m, model_b.spec.id)
                {
                    seen_totals.lock().unwrap().push(total_bytes);
                }
            })
        })
        .unwrap();

    start_and_wait_ready(&mgr, model_b.spec.id, server);

    let first_total = seen_totals
        .lock()
        .unwrap()
        .first()
        .copied()
        .expect("expected at least one Downloading progress notification");
    let expected_total = model_b.spec.estimated_bytes + rt_fx.spec.estimated_bytes;
    assert_eq!(
        first_total, expected_total,
        "job must redownload corrupted runtime (total_bytes should be model+runtime)"
    );
    assert_eq!(
        pre_required_bytes, first_total,
        "MissingModel.required_bytes shown before download must match actual download total_bytes"
    );

    // After completion runtime hash is repaired and temp dir clean.
    assert!(verify_runtime_integrity(&dirs.runtime_dir, &rt_fx.spec));
    assert_eq!(fs::read(&dll_path).unwrap(), orig_dll);
    assert!(temp_dir_entries(dirs).is_empty());
    assert!(!ort_runtime_initialized());
}

#[test]
fn ocr_manager_drop_with_short_idle_ttl_and_stalled_download_does_not_hang() {
    let env = Env::new("local-drop-test", "/m", "/unused-drop-rt.zip", 1);
    let big_rt = patterned_bytes(4 * 1024 * 1024, 241);
    env.server
        .set_route("/drop-stall.zip", stalled_reply(big_rt.clone()));
    let rt_spec = runtime_spec_for_bytes(leak_urls([env.server.url("/drop-stall.zip")]), &big_rt);
    let dirs = env.dirs.clone();

    // Also exercise plain short idle_ttl drop without any timer thread ever spawned (lazy).
    for ttl_ms in [0u64, 1, 10] {
        let mgr = OcrManager::with_idle_ttl(
            Arc::new(DummySystemOcr),
            dirs.clone(),
            Duration::from_millis(ttl_ms),
        );
        mgr.set_idle_ttl(Duration::from_millis(ttl_ms));
        mgr.configure_downloader(vec![env.model.spec], rt_spec, true);
        let _ = mgr.list_engines();
        drop(mgr);
    }

    let mgr = OcrManager::with_idle_ttl(
        Arc::new(DummySystemOcr),
        dirs.clone(),
        Duration::from_millis(5),
    );
    mgr.set_idle_ttl(Duration::from_millis(5));
    mgr.configure_downloader(vec![env.model.spec], rt_spec, true);
    let mgr = Arc::new(mgr);

    mgr.start_model_download(env.model.spec.id).unwrap();
    assert!(poll_until(Duration::from_secs(5), || {
        is_downloading(&mgr, env.model.spec.id) && env.server.bytes_sent() >= 65_536
    }));

    // Drop the last strong reference on a helper thread with timeout guard.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        drop(mgr);
        let _ = done_tx.send(started.elapsed());
    });
    let drop_dur = done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("OcrManager::drop hung with short idle_ttl / active stalled download");
    assert!(
        drop_dur < Duration::from_secs(2),
        "OcrManager::drop took too long: {drop_dur:?}"
    );

    // Background download worker should also abort via cancel signal and clean temp job dir.
    env.server.stop();
    assert!(poll_until(Duration::from_secs(5), || {
        temp_dir_entries(&dirs).is_empty()
    }));
}
