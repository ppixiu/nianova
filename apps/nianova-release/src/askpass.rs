//! Ephemeral loopback askpass session cache for a single release or rollback operation.
//!
//! Secrets live strictly in process memory for the lifetime of [`AskpassSession`], are never
//! written to disk or logs, and are authenticated with a random per-session token.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

pub const ASKPASS_ENV_FLAG: &str = "NIANOVA_RELEASE_ASKPASS";
pub const ASKPASS_ADDR_ENV: &str = "NIANOVA_RELEASE_ASKPASS_ADDR";
pub const ASKPASS_TOKEN_ENV: &str = "NIANOVA_RELEASE_ASKPASS_TOKEN";

const MAX_MESSAGE_BYTES: u64 = 64 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Get {
        token: String,
        prompt: String,
    },
    Put {
        token: String,
        prompt: String,
        secret: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct GetResponse {
    hit: bool,
    retry: bool,
    #[serde(default)]
    secret: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AckResponse {
    ok: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CacheLookup {
    Hit(String),
    Miss { retry: bool },
}

#[derive(Default)]
struct SessionCache {
    secrets: HashMap<String, String>,
    served_in_cmd: HashSet<String>,
}

impl SessionCache {
    fn begin_command(&mut self) {
        self.served_in_cmd.clear();
    }

    fn evict_last_served(&mut self) {
        for key in self.served_in_cmd.drain() {
            self.secrets.remove(&key);
        }
    }

    fn get(&mut self, prompt: &str) -> CacheLookup {
        let key = normalize_prompt(prompt);
        if self.served_in_cmd.contains(&key) {
            // Same command re-prompting for the same key means the previous secret was rejected.
            self.secrets.remove(&key);
            return CacheLookup::Miss { retry: true };
        }
        if let Some(secret) = self.secrets.get(&key).cloned() {
            self.served_in_cmd.insert(key);
            CacheLookup::Hit(secret)
        } else {
            CacheLookup::Miss { retry: false }
        }
    }

    fn put(&mut self, prompt: &str, secret: String) {
        let key = normalize_prompt(prompt);
        self.secrets.insert(key.clone(), secret);
        self.served_in_cmd.insert(key);
    }

    fn clear(&mut self) {
        self.served_in_cmd.clear();
        self.secrets.clear();
    }
}

fn normalize_prompt(prompt: &str) -> String {
    prompt.trim().to_owned()
}

fn generate_session_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let mut out = String::with_capacity(64);
    for round in 0u64..4 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(round);
        hasher.write_u32(pid);
        hasher.write_u128(nanos);
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out
}

fn tokens_match(expected: &str, actual: &str) -> bool {
    let a = expected.as_bytes();
    let b = actual.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn read_bounded_line(stream: &mut TcpStream) -> Result<String> {
    let mut reader = BufReader::new(stream.take(MAX_MESSAGE_BYTES));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line)
}

fn write_json_line<T: Serialize>(stream: &mut TcpStream, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

/// Parent-side in-memory askpass cache scoped to a single release or rollback operation.
pub struct AskpassSession {
    addr: String,
    token: String,
    cache: Arc<Mutex<SessionCache>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AskpassSession {
    pub fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("启动本地临时认证缓存服务失败")?;
        let addr = listener.local_addr()?.to_string();
        listener.set_nonblocking(true)?;
        let token = generate_session_token();
        let cache = Arc::new(Mutex::new(SessionCache::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_cache = Arc::clone(&cache);
        let thread_stop = Arc::clone(&stop);
        let thread_token = token.clone();
        let thread = std::thread::Builder::new()
            .name("nianova-askpass-cache".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // Winsock2 `accept` inherits the listener's nonblocking flag,
                            // which `set_read_timeout` alone does not clear.
                            if stream.set_nonblocking(false).is_err() {
                                continue;
                            }
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                            handle_client(&mut stream, &thread_token, &thread_cache);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
            .context("启动本地临时认证缓存线程失败")?;

        Ok(Self {
            addr,
            token,
            cache,
            stop,
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn begin_command(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.begin_command();
        }
    }

    pub fn evict_last_served(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.evict_last_served();
        }
    }
}

impl Drop for AskpassSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
        }
    }
}

fn handle_client(stream: &mut TcpStream, expected_token: &str, cache: &Arc<Mutex<SessionCache>>) {
    let Ok(line) = read_bounded_line(stream) else {
        return;
    };
    let Ok(req) = serde_json::from_str::<Request>(&line) else {
        return;
    };
    match req {
        Request::Get { token, prompt } => {
            if !tokens_match(expected_token, &token) {
                let _ = write_json_line(
                    stream,
                    &GetResponse {
                        hit: false,
                        retry: false,
                        secret: None,
                    },
                );
                return;
            }
            let lookup = cache
                .lock()
                .map(|mut guard| guard.get(&prompt))
                .unwrap_or(CacheLookup::Miss { retry: false });
            let resp = match lookup {
                CacheLookup::Hit(secret) => GetResponse {
                    hit: true,
                    retry: false,
                    secret: Some(secret),
                },
                CacheLookup::Miss { retry } => GetResponse {
                    hit: false,
                    retry,
                    secret: None,
                },
            };
            let _ = write_json_line(stream, &resp);
        }
        Request::Put {
            token,
            prompt,
            secret,
        } => {
            if !tokens_match(expected_token, &token) {
                let _ = write_json_line(stream, &AckResponse { ok: false });
                return;
            }
            if let Ok(mut guard) = cache.lock() {
                guard.put(&prompt, secret);
            }
            let _ = write_json_line(stream, &AckResponse { ok: true });
        }
    }
}

/// Child-side client used by the spawned askpass helper process to reuse session secrets.
#[derive(Clone, Debug)]
pub struct AskpassClientConfig {
    addr: String,
    token: String,
}

impl AskpassClientConfig {
    pub fn from_env() -> Option<Self> {
        let addr = std::env::var(ASKPASS_ADDR_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        let token = std::env::var(ASKPASS_TOKEN_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        Some(Self { addr, token })
    }

    fn connect(&self) -> Result<TcpStream> {
        let stream = TcpStream::connect(&self.addr)?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        Ok(stream)
    }

    pub fn try_get_cached(&self, prompt: &str) -> CacheLookup {
        let Ok(mut stream) = self.connect() else {
            return CacheLookup::Miss { retry: false };
        };
        let req = Request::Get {
            token: self.token.clone(),
            prompt: prompt.to_owned(),
        };
        if write_json_line(&mut stream, &req).is_err() {
            return CacheLookup::Miss { retry: false };
        }
        let Ok(line) = read_bounded_line(&mut stream) else {
            return CacheLookup::Miss { retry: false };
        };
        let Ok(resp) = serde_json::from_str::<GetResponse>(&line) else {
            return CacheLookup::Miss { retry: false };
        };
        if resp.hit
            && let Some(secret) = resp.secret
        {
            CacheLookup::Hit(secret)
        } else {
            CacheLookup::Miss { retry: resp.retry }
        }
    }

    pub fn store_secret(&self, prompt: &str, secret: &str) {
        let Ok(mut stream) = self.connect() else {
            return;
        };
        let req = Request::Put {
            token: self.token.clone(),
            prompt: prompt.to_owned(),
            secret: secret.to_owned(),
        };
        let _ = write_json_line(&mut stream, &req);
        let _ = read_bounded_line(&mut stream);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_caches_across_commands_and_evicts_on_same_command_retry() {
        let session = AskpassSession::start().unwrap();
        let client = AskpassClientConfig {
            addr: session.addr().to_owned(),
            token: session.token().to_owned(),
        };
        let prompt = "Enter passphrase for key '/c/Users/dev/.ssh/id_ed25519': ";

        // First command: miss -> user enters wrong secret and remembers.
        session.begin_command();
        assert_eq!(
            client.try_get_cached(prompt),
            CacheLookup::Miss { retry: false }
        );
        client.store_secret(prompt, "wrong-pass");

        // Same command asks again -> evicts wrong secret and signals retry.
        assert_eq!(
            client.try_get_cached(prompt),
            CacheLookup::Miss { retry: true }
        );
        client.store_secret(prompt, "right-pass");

        // Next command reuses remembered secret without prompting.
        session.begin_command();
        assert_eq!(
            client.try_get_cached(prompt),
            CacheLookup::Hit("right-pass".into())
        );

        // If a command ultimately fails, evicted secret is not reused blindly.
        session.evict_last_served();
        session.begin_command();
        assert_eq!(
            client.try_get_cached(prompt),
            CacheLookup::Miss { retry: false }
        );
    }

    #[test]
    fn session_rejects_wrong_token_and_separates_prompts() {
        let session = AskpassSession::start().unwrap();
        let good = AskpassClientConfig {
            addr: session.addr().to_owned(),
            token: session.token().to_owned(),
        };
        let bad = AskpassClientConfig {
            addr: session.addr().to_owned(),
            token: "0000".into(),
        };

        session.begin_command();
        good.store_secret("Prompt A:", "secret-a");
        bad.store_secret("Prompt A:", "injected");

        session.begin_command();
        assert_eq!(
            bad.try_get_cached("Prompt A:"),
            CacheLookup::Miss { retry: false }
        );
        assert_eq!(
            good.try_get_cached("Prompt B:"),
            CacheLookup::Miss { retry: false }
        );
        assert_eq!(
            good.try_get_cached("Prompt A:"),
            CacheLookup::Hit("secret-a".into())
        );
    }

    #[test]
    fn accepted_stream_waits_for_delayed_client_payload_on_windows() {
        let session = AskpassSession::start().unwrap();
        let prompt = "Prompt Delayed:";
        let secret = "secret-delayed";

        // Connect first and delay the payload past the 10ms accept poll interval so the
        // server has already accepted the socket and entered `read_bounded_line`.
        let mut put_stream = TcpStream::connect(session.addr()).unwrap();
        put_stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        std::thread::sleep(Duration::from_millis(35));
        let put_req = Request::Put {
            token: session.token().to_owned(),
            prompt: prompt.to_owned(),
            secret: secret.to_owned(),
        };
        write_json_line(&mut put_stream, &put_req).unwrap();
        let put_line = read_bounded_line(&mut put_stream).unwrap();
        let ack: AckResponse = serde_json::from_str(&put_line).unwrap();
        assert!(ack.ok);
        drop(put_stream);

        // Start a new command so `served_in_cmd` does not treat the read as a retry.
        session.begin_command();

        let mut get_stream = TcpStream::connect(session.addr()).unwrap();
        get_stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        std::thread::sleep(Duration::from_millis(35));
        let get_req = Request::Get {
            token: session.token().to_owned(),
            prompt: prompt.to_owned(),
        };
        write_json_line(&mut get_stream, &get_req).unwrap();
        let get_line = read_bounded_line(&mut get_stream).unwrap();
        let resp: GetResponse = serde_json::from_str(&get_line).unwrap();
        assert!(resp.hit);
        assert!(!resp.retry);
        assert_eq!(resp.secret.as_deref(), Some(secret));
    }
}
