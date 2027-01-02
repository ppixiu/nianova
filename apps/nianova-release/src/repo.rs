//! Repository inspection, version bumping, release metadata, and git/cargo release operations.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use async_channel::Sender;
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::askpass::{ASKPASS_ADDR_ENV, ASKPASS_ENV_FLAG, ASKPASS_TOKEN_ENV, AskpassSession};

pub const RELEASE_META_FILENAME: &str = "release-meta.json";
pub const DEFAULT_GITHUB_REPO_URL: &str = "https://github.com/ppixiu/nianova";
pub const CI_PREFLIGHT_CHECKS: &str = "fmt + Clippy + 工作区测试";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRemote {
    pub name: String,
    pub push_url: String,
}

impl GitRemote {
    pub fn display_label(&self) -> String {
        format!("{} ({})", self.name, shorten_remote_url(&self.push_url))
    }
}

pub fn shorten_remote_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.chars().count() <= 44 {
        return trimmed.to_owned();
    }
    let prefix: String = trimmed.chars().take(20).collect();
    let suffix: String = trimmed
        .chars()
        .rev()
        .take(21)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

/// Parses `git remote -v` output, preferring each remote's `(push)` URL.
pub fn parse_git_remotes(output: &str) -> Vec<GitRemote> {
    let mut remotes: Vec<GitRemote> = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(url) = parts.next() else {
            continue;
        };
        let kind = parts.next().unwrap_or("");
        let is_push = kind.contains("push");
        if let Some(existing) = remotes.iter_mut().find(|r| r.name == name) {
            if is_push {
                existing.push_url = url.to_owned();
            }
        } else {
            remotes.push(GitRemote {
                name: name.to_owned(),
                push_url: url.to_owned(),
            });
        }
    }
    remotes
}

/// Derives `https://github.com/<owner>/<repo>` from HTTPS or SSH GitHub remote URLs
/// (including SSH host aliases such as `git@github-work:owner/repo.git`).
pub fn derive_github_repo_url(remote_url: &str) -> Option<String> {
    let trimmed = remote_url.trim().trim_end_matches('/');
    let path = if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let (host, p) = rest.split_once('/')?;
        let host_only = host.rsplit('@').next().unwrap_or(host);
        if !host_only.to_ascii_lowercase().contains("github") {
            return None;
        }
        p
    } else if let Some((left, right)) = trimmed.split_once(':') {
        let host_only = left.rsplit('@').next().unwrap_or(left);
        if !host_only.to_ascii_lowercase().contains("github") {
            return None;
        }
        right
    } else {
        return None;
    };
    let clean = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    let mut segs = clean.split('/');
    let owner = segs.next()?;
    let repo = segs.next()?;
    if owner.is_empty() || repo.is_empty() || segs.next().is_some() {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}"))
}

pub fn default_remote_index(remotes: &[GitRemote]) -> usize {
    remotes.iter().position(|r| r.name == "origin").unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BumpKind {
    Patch,
    Minor,
    Major,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseMeta {
    pub version: String,
    #[serde(default)]
    pub breaking_update: bool,
    #[serde(default)]
    pub breaking_reason: Option<String>,
    #[serde(default)]
    pub min_compatible_version: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub notes_md: String,
}

#[derive(Clone, Debug)]
pub struct RepoStatus {
    pub repo_root: PathBuf,
    pub branch: String,
    pub dirty_files: Vec<String>,
    pub current_version: String,
    pub latest_tag: Option<String>,
    pub remotes: Vec<GitRemote>,
    pub commit_notes_draft: String,
    pub commit_count: usize,
    pub prev_meta: Option<ReleaseMeta>,
    pub current_version_tagged: bool,
}

#[derive(Clone, Debug)]
pub struct ReleaseRequest {
    pub repo_root: PathBuf,
    pub current_version: String,
    pub new_version: String,
    pub remote_name: String,
    pub breaking_update: bool,
    pub breaking_reason: String,
    pub min_compatible_version: Option<String>,
    pub draft_only: bool,
    pub notes_md: String,
    pub push_to_remote: bool,
    pub run_local_build_check: bool,
    pub allow_non_main: bool,
    pub allow_current_untagged: bool,
    pub run_preflight_checks: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Step,
    Success,
    Warn,
    Error,
}

#[derive(Clone, Debug)]
pub enum WorkerMsg {
    Log(LogLevel, String),
    Done(String),
    Failed(String),
}

pub fn find_repo_root() -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.to_path_buf());
    }
    for start in candidates {
        for ancestor in start.ancestors() {
            let cargo = ancestor.join("Cargo.toml");
            if cargo.is_file()
                && let Ok(text) = fs::read_to_string(&cargo)
                && text.contains("[workspace.package]")
                && text.contains("nianova-app")
            {
                return Ok(ancestor.to_path_buf());
            }
        }
    }
    bail!("未找到 Nianova 仓库根目录（需包含 Cargo.toml 与 [workspace.package]）")
}

pub fn parse_stable_version(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    let core = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let parsed = Version::parse(core).ok()?;
    if !parsed.pre.is_empty() || !parsed.build.is_empty() {
        return None;
    }
    Some(parsed)
}

pub fn bump_version(current: &str, kind: BumpKind) -> Result<String> {
    let mut ver = parse_stable_version(current)
        .ok_or_else(|| anyhow::anyhow!("当前版本号格式无效：{current}"))?;
    match kind {
        BumpKind::Patch => {
            ver.patch += 1;
        }
        BumpKind::Minor => {
            ver.minor += 1;
            ver.patch = 0;
        }
        BumpKind::Major => {
            ver.major += 1;
            ver.minor = 0;
            ver.patch = 0;
        }
    }
    Ok(ver.to_string())
}

pub fn validate_release_version(current: &str, target: &str) -> Result<Version> {
    validate_release_version_with_mode(current, target, false)
}

pub fn validate_release_version_with_mode(
    current: &str,
    target: &str,
    allow_current_untagged: bool,
) -> Result<Version> {
    let cur = parse_stable_version(current)
        .ok_or_else(|| anyhow::anyhow!("当前版本号无效：{current}"))?;
    let next = parse_stable_version(target)
        .ok_or_else(|| anyhow::anyhow!("新版本号必须为稳定版 MAJOR.MINOR.PATCH 格式：{target}"))?;
    if next < cur {
        bail!("新版本号 v{next} 不能低于当前版本 v{cur}");
    }
    if next == cur && !allow_current_untagged {
        bail!("新版本号 v{next} 必须大于当前版本 v{cur}");
    }
    Ok(next)
}

pub fn parse_workspace_version(cargo_toml: &str) -> Result<String> {
    let mut in_section = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed == "[workspace.package]" {
            in_section = true;
            continue;
        }
        if in_section && trimmed.starts_with('[') {
            break;
        }
        if in_section && let Some(rest) = trimmed.strip_prefix("version") {
            let rest = rest.trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let val = after_eq.trim();
                if let Some(inner) = val.strip_prefix('"').and_then(|s| s.split('"').next()) {
                    return Ok(inner.to_owned());
                }
            }
        }
    }
    bail!("未能从 Cargo.toml 的 [workspace.package] 读取 version")
}

/// Replaces `version = "..."` strictly inside `[workspace.package]`, preserving line endings.
pub fn replace_workspace_version(cargo_toml: &str, new_version: &str) -> Result<String> {
    let _ = parse_stable_version(new_version)
        .ok_or_else(|| anyhow::anyhow!("无效的稳定版版本号：{new_version}"))?;
    let line_ending = if cargo_toml.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let trailing_newline = cargo_toml.ends_with('\n');
    let mut in_section = false;
    let mut replaced = false;
    let mut out = Vec::new();

    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed == "[workspace.package]" {
            in_section = true;
            out.push(line.to_owned());
            continue;
        }
        if in_section && trimmed.starts_with('[') {
            in_section = false;
        }
        if in_section
            && !replaced
            && let Some(idx) = line.find("version")
            && line[..idx].trim().is_empty()
            && line[idx + "version".len()..].trim_start().starts_with('=')
        {
            let indent = &line[..idx];
            out.push(format!("{indent}version = \"{new_version}\""));
            replaced = true;
            continue;
        }
        out.push(line.to_owned());
    }

    if !replaced {
        bail!("未能在 Cargo.toml 的 [workspace.package] 找到可替换的 version 字段");
    }
    let mut joined = out.join(line_ending);
    if trailing_newline {
        joined.push_str(line_ending);
    }
    Ok(joined)
}

pub fn compute_effective_min_compat(
    new_version: &str,
    breaking: bool,
    explicit_input: &str,
    prev_min_compat: Option<&str>,
) -> Result<Option<String>> {
    let explicit = explicit_input.trim();
    if !explicit.is_empty() {
        let parsed = parse_stable_version(explicit)
            .ok_or_else(|| anyhow::anyhow!("最低兼容版本格式无效：{explicit}"))?;
        let new_ver = parse_stable_version(new_version)
            .ok_or_else(|| anyhow::anyhow!("新版本号格式无效：{new_version}"))?;
        if parsed > new_ver {
            bail!("最低兼容版本 v{parsed} 不能高于新版本 v{new_ver}");
        }
        return Ok(Some(parsed.to_string()));
    }
    if breaking {
        return Ok(Some(new_version.trim().to_owned()));
    }
    if let Some(prev) = prev_min_compat.map(str::trim).filter(|s| !s.is_empty())
        && let Some(parsed) = parse_stable_version(prev)
    {
        return Ok(Some(parsed.to_string()));
    }
    Ok(None)
}

pub fn read_release_meta(repo_root: &Path) -> Option<ReleaseMeta> {
    let path = repo_root.join(RELEASE_META_FILENAME);
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn write_release_meta(repo_root: &Path, meta: &ReleaseMeta) -> Result<()> {
    let path = repo_root.join(RELEASE_META_FILENAME);
    let mut json = serde_json::to_string_pretty(meta)?;
    json.push('\n');
    fs::write(&path, json).with_context(|| format!("写入 {} 失败", path.display()))
}

fn run_cmd(repo_root: &Path, program: &str, args: &[&str]) -> Result<String> {
    run_cmd_impl(repo_root, program, args, false, None)
}

fn run_git_remote_cmd(
    repo_root: &Path,
    args: &[&str],
    askpass: Option<&AskpassSession>,
) -> Result<String> {
    if let Some(session) = askpass {
        session.begin_command();
    }
    let result = run_cmd_impl(repo_root, "git", args, true, askpass);
    if result.is_err()
        && let Some(session) = askpass
    {
        session.evict_last_served();
    }
    result
}

fn run_cmd_impl(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    enable_askpass: bool,
    askpass: Option<&AskpassSession>,
) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(repo_root).stdin(Stdio::null());
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
    if enable_askpass && let Ok(exe) = std::env::current_exe() {
        let exe_str = exe.to_string_lossy().into_owned();
        let git_askpass = exe_str.replace('\\', "/");
        // Git/OpenSSH invoke the executable directly with the prompt as argv[1] (no custom flags),
        // so mark the child env so the spawned process opens the password dialog instead of the main UI.
        cmd.env(ASKPASS_ENV_FLAG, "1")
            .env("SSH_ASKPASS", &exe_str)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", "nianova-release:0")
            .env("GIT_ASKPASS", &git_askpass)
            .env("GIT_TERMINAL_PROMPT", "0");
        if let Some(session) = askpass {
            cmd.env(ASKPASS_ADDR_ENV, session.addr())
                .env(ASKPASS_TOKEN_ENV, session.token());
        }
    }
    let output = cmd
        .output()
        .with_context(|| format!("执行命令失败：{program} {}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!("{program} {} 失败：{detail}", args.join(" "));
    }
    Ok(stdout)
}

pub fn inspect_repo(repo_root: &Path) -> Result<RepoStatus> {
    let cargo_text =
        fs::read_to_string(repo_root.join("Cargo.toml")).context("读取 Cargo.toml 失败")?;
    let current_version = parse_workspace_version(&cargo_text)?;
    let branch = run_cmd(repo_root, "git", &["rev-parse", "--abbrev-ref", "HEAD"])
        .context("读取当前 Git 分支失败")?
        .trim()
        .to_owned();
    let status_out =
        run_cmd(repo_root, "git", &["status", "--porcelain"]).context("读取 Git 工作区状态失败")?;
    let dirty_files: Vec<String> = status_out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    let latest_tag = run_cmd(
        repo_root,
        "git",
        &["describe", "--tags", "--abbrev=0", "--match", "v*"],
    )
    .ok()
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty());

    let remotes_out =
        run_cmd(repo_root, "git", &["remote", "-v"]).context("读取 Git 远程仓库列表失败")?;
    let remotes = parse_git_remotes(&remotes_out);

    let (commit_notes_draft, commit_count) = collect_commit_notes(repo_root, latest_tag.as_deref());
    let prev_meta = read_release_meta(repo_root);
    let current_tag_name = format!("v{current_version}");
    let current_version_tagged = run_cmd(repo_root, "git", &["tag", "-l", &current_tag_name])
        .map(|out| out.lines().any(|line| line.trim() == current_tag_name))
        .unwrap_or(false);

    Ok(RepoStatus {
        repo_root: repo_root.to_path_buf(),
        branch,
        dirty_files,
        current_version,
        latest_tag,
        remotes,
        commit_notes_draft,
        commit_count,
        prev_meta,
        current_version_tagged,
    })
}

pub fn collect_commit_notes(repo_root: &Path, prev_tag: Option<&str>) -> (String, usize) {
    let range = prev_tag.map(|tag| format!("{tag}..HEAD"));
    let args: Vec<&str> = match &range {
        Some(r) => vec![
            "-c",
            "core.quotepath=false",
            "log",
            r.as_str(),
            "--no-merges",
            "--pretty=format:- %s (%h)",
        ],
        None => vec![
            "-c",
            "core.quotepath=false",
            "log",
            "HEAD",
            "--no-merges",
            "-n",
            "50",
            "--pretty=format:- %s (%h)",
        ],
    };
    let out = run_cmd(repo_root, "git", &args).unwrap_or_default();
    let lines: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return ("- （暂无新增提交记录）".into(), 0);
    }
    let body = format!("### 更新内容\n\n{}", lines.join("\n"));
    (body, lines.len())
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("读取 {} 失败", path.display())),
    }
}

struct ReleaseRollbackState {
    repo_root: PathBuf,
    orig_head: String,
    commit_msg: String,
    tag: String,
    remote_name: String,
    original_cargo: Vec<u8>,
    original_lock: Option<Vec<u8>>,
    original_meta: Option<Vec<u8>>,
    wrote_files: bool,
    committed: bool,
    created_local_tag: bool,
    pushed_head: bool,
}

impl ReleaseRollbackState {
    fn needs_rollback(&self) -> bool {
        self.wrote_files || self.committed || self.created_local_tag
    }
}

fn restore_release_files(
    repo_root: &Path,
    original_cargo: &[u8],
    original_lock: Option<&[u8]>,
    original_meta: Option<&[u8]>,
) -> Result<()> {
    let mut errors = Vec::new();

    // Unstage release files first so the index matches HEAD before restoring working-tree bytes.
    let _ = run_cmd(
        repo_root,
        "git",
        &[
            "reset",
            "-q",
            "HEAD",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            RELEASE_META_FILENAME,
        ],
    );

    let cargo_path = repo_root.join("Cargo.toml");
    if let Err(err) = fs::write(&cargo_path, original_cargo) {
        errors.push(format!("恢复 Cargo.toml 失败：{err}"));
    }

    let lock_path = repo_root.join("Cargo.lock");
    match original_lock {
        Some(bytes) => {
            if let Err(err) = fs::write(&lock_path, bytes) {
                errors.push(format!("恢复 Cargo.lock 失败：{err}"));
            }
        }
        None => {
            if let Err(err) = fs::remove_file(&lock_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                errors.push(format!("移除新增 Cargo.lock 失败：{err}"));
            }
        }
    }

    let meta_path = repo_root.join(RELEASE_META_FILENAME);
    match original_meta {
        Some(bytes) => {
            if let Err(err) = fs::write(&meta_path, bytes) {
                errors.push(format!("恢复 {RELEASE_META_FILENAME} 失败：{err}"));
            }
        }
        None => {
            if let Err(err) = fs::remove_file(&meta_path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                errors.push(format!("移除新增 {RELEASE_META_FILENAME} 失败：{err}"));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("；"));
    }
}

fn run_capture_cmd(repo_root: &Path, program: &str, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.output()
        .with_context(|| format!("执行命令失败：{program} {}", args.join(" ")))
}

const PREFLIGHT_COMMANDS: &[&[&str]] = &[
    &["fmt", "--all", "--", "--check"],
    &[
        "clippy",
        "--locked",
        "--workspace",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ],
    &["test", "--locked", "--workspace"],
];

fn log_check_failure_output(
    check: &str,
    output: &std::process::Output,
    log: &impl Fn(LogLevel, String),
) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut selected = match check {
        "fmt" => lines.clone(),
        "test" => {
            let mut diagnostics = Vec::new();
            let mut follows_panic = false;
            for &line in &lines {
                let trimmed = line.trim_start();
                let panic = trimmed.contains("panicked at ");
                if follows_panic
                    || panic
                    || trimmed.ends_with(" ... FAILED")
                    || trimmed.starts_with("test result: FAILED")
                    || trimmed.starts_with("error:")
                    || trimmed.starts_with("error[")
                    || trimmed.starts_with("Caused by:")
                    || trimmed.starts_with("assertion ")
                    || trimmed.starts_with("left:")
                    || trimmed.starts_with("right:")
                    || (trimmed.starts_with("---- ") && trimmed.ends_with(" ----"))
                {
                    diagnostics.push(line);
                }
                follows_panic = panic;
            }
            diagnostics
        }
        _ => lines
            .iter()
            .copied()
            .filter(|line| {
                ["error", "warning", "-->", "note:", "help:"]
                    .iter()
                    .any(|pattern| line.contains(*pattern))
            })
            .collect(),
    };
    const MAX_LINES: usize = 120;
    const MAX_LINE_CHARS: usize = 1000;
    if selected.is_empty() {
        selected.extend_from_slice(&lines[lines.len().saturating_sub(MAX_LINES)..]);
    }
    for line in selected.iter().take(MAX_LINES) {
        let level = if line.trim_start().starts_with("error") {
            LogLevel::Error
        } else {
            LogLevel::Warn
        };
        let mut chars = line.chars();
        let mut text: String = chars.by_ref().take(MAX_LINE_CHARS).collect();
        if chars.next().is_some() {
            text.push('…');
        }
        log(level, text);
    }
    let omitted = lines.len() - selected.len().min(MAX_LINES);
    if omitted > 0 {
        log(
            LogLevel::Warn,
            format!("…已省略 {omitted} 行输出，重跑命令可查看完整日志"),
        );
    }
}

/// Runs the same three Cargo checks as Windows CI against the current workspace files.
pub fn run_ci_preflight(repo_root: &Path, log: &impl Fn(LogLevel, String)) -> Result<()> {
    for (index, args) in PREFLIGHT_COMMANDS.iter().enumerate() {
        let command = format!("cargo {}", args.join(" "));
        log(
            LogLevel::Step,
            format!(
                "预检 {}/{} · 执行 {command}",
                index + 1,
                PREFLIGHT_COMMANDS.len()
            ),
        );
        let output = run_capture_cmd(repo_root, "cargo", args)?;
        if !output.status.success() {
            log_check_failure_output(args[0], &output, log);
            if args[0] == "fmt" {
                log(LogLevel::Warn, "可运行 cargo fmt --all 修复格式差异".into());
            }
            log(LogLevel::Warn, format!("重跑命令：{command}"));
            bail!("门禁预检未通过：{command}（{}）", output.status);
        }
        log(LogLevel::Success, format!("{command} 通过"));
    }
    Ok(())
}

/// Runs only the CI gate preflight and reports progress through `WorkerMsg`.
pub fn run_preflight_only(repo_root: &Path, tx: &Sender<WorkerMsg>) {
    let log = |level: LogLevel, msg: String| {
        let _ = tx.try_send(WorkerMsg::Log(level, msg));
    };
    match run_ci_preflight(repo_root, &log) {
        Ok(()) => {
            let msg = format!("门禁预检通过（{CI_PREFLIGHT_CHECKS}）");
            let _ = tx.try_send(WorkerMsg::Done(msg));
        }
        Err(err) => {
            let _ = tx.try_send(WorkerMsg::Failed(format!("{err:#}")));
        }
    }
}

fn has_staged_release_changes(repo_root: &Path) -> Result<bool> {
    let output = run_capture_cmd(
        repo_root,
        "git",
        &[
            "diff",
            "--cached",
            "--quiet",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            RELEASE_META_FILENAME,
        ],
    )?;
    match output.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            bail!("检查暂存区发布文件差异失败（git diff --cached --quiet）：{stderr}");
        }
    }
}

fn is_expected_release_commit(repo_root: &Path, orig_head: &str, commit_msg: &str) -> bool {
    let Ok(head) = run_cmd(repo_root, "git", &["rev-parse", "HEAD"]) else {
        return false;
    };
    if head.trim() == orig_head {
        return false;
    }
    let Ok(parent) = run_cmd(repo_root, "git", &["rev-parse", "HEAD~1"]) else {
        return false;
    };
    if parent.trim() != orig_head {
        return false;
    }
    let Ok(subject) = run_cmd(repo_root, "git", &["log", "-1", "--format=%s", "HEAD"]) else {
        return false;
    };
    subject.trim() == commit_msg
}

fn rollback_failed_release(state: &ReleaseRollbackState, log: &impl Fn(String)) -> String {
    if !state.needs_rollback() {
        return String::new();
    }

    log("发布失败，开始自动撤回本地变更…".into());
    let mut actions = Vec::new();
    let mut issues = Vec::new();

    if state.created_local_tag {
        match run_cmd(&state.repo_root, "git", &["tag", "-d", &state.tag]) {
            Ok(_) => actions.push(format!("已删除本地标签 {}", state.tag)),
            Err(err) => issues.push(format!("删除本地标签 {} 失败：{err:#}", state.tag)),
        }
    }

    if state.pushed_head {
        // Never reset or force-push a commit that already reached the remote branch.
        actions.push(format!(
            "分支提交已推送到 {}（保留本地与远程提交，未执行强推回退）",
            state.remote_name
        ));
    } else {
        let expected_commit =
            is_expected_release_commit(&state.repo_root, &state.orig_head, &state.commit_msg);
        if state.committed || expected_commit {
            if expected_commit {
                match run_cmd(
                    &state.repo_root,
                    "git",
                    &["reset", "--hard", &state.orig_head],
                ) {
                    Ok(_) => actions.push("已回退本地发布提交并还原工作区".into()),
                    Err(err) => issues.push(format!("回退本地发布提交失败：{err:#}")),
                }
            } else {
                issues.push(
                    "检测到 HEAD 已偏离预期发布提交，跳过 git reset --hard 以防误删改动".into(),
                );
            }
        } else if state.wrote_files {
            match restore_release_files(
                &state.repo_root,
                &state.original_cargo,
                state.original_lock.as_deref(),
                state.original_meta.as_deref(),
            ) {
                Ok(_) => actions.push(format!(
                    "已还原 Cargo.toml、Cargo.lock 与 {RELEASE_META_FILENAME} 并取消暂存"
                )),
                Err(err) => issues.push(format!("还原文件失败：{err:#}")),
            }
        }
    }

    let summary = if issues.is_empty() {
        format!("自动撤回完成：{}", actions.join("；"))
    } else if actions.is_empty() {
        format!("自动撤回未完全成功：{}", issues.join("；"))
    } else {
        format!(
            "自动撤回部分完成：{}；需手动检查：{}",
            actions.join("；"),
            issues.join("；")
        )
    };
    log(summary.clone());
    summary
}

pub fn execute_release(req: ReleaseRequest, tx: &Sender<WorkerMsg>) {
    let log = |level: LogLevel, msg: String| {
        let _ = tx.try_send(WorkerMsg::Log(level, msg));
    };

    let mut rollback: Option<ReleaseRollbackState> = None;

    let result = (|| -> Result<String> {
        let next_ver = validate_release_version_with_mode(
            &req.current_version,
            &req.new_version,
            req.allow_current_untagged,
        )?;
        let next_str = next_ver.to_string();
        let tag = format!("v{next_str}");
        log(
            LogLevel::Step,
            format!("准备发布 {tag}（当前版本 v{}）", req.current_version),
        );

        let status = inspect_repo(&req.repo_root)?;
        if status.current_version != req.current_version {
            bail!(
                "工作区版本已变为 v{}，请重新确认发布",
                status.current_version
            );
        }
        if !status.dirty_files.is_empty() {
            bail!(
                "工作区存在 {} 个未提交改动，请先提交或暂存后再发布",
                status.dirty_files.len()
            );
        }
        if status.branch != "main" && !req.allow_non_main {
            bail!(
                "当前分支为 {}（非 main），如需继续请勾选允许非 main 分支",
                status.branch
            );
        }

        // Check tag does not already exist locally.
        if let Ok(existing) = run_cmd(&req.repo_root, "git", &["tag", "-l", &tag])
            && existing.lines().any(|l| l.trim() == tag)
        {
            bail!("本地已存在标签 {tag}，请先撤回或使用更高版本号");
        }

        let remote_name = req.remote_name.trim();
        if req.push_to_remote && remote_name.is_empty() {
            bail!("未选择目标远程仓库，请先配置或选择 git remote");
        }

        let orig_head = run_cmd(&req.repo_root, "git", &["rev-parse", "HEAD"])
            .context("读取当前 HEAD 失败")?
            .trim()
            .to_owned();
        let cargo_path = req.repo_root.join("Cargo.toml");
        let lock_path = req.repo_root.join("Cargo.lock");
        let meta_path = req.repo_root.join(RELEASE_META_FILENAME);
        let original_cargo_bytes = fs::read(&cargo_path).context("备份 Cargo.toml 失败")?;
        let original_lock_bytes = read_optional_bytes(&lock_path)?;
        let original_meta_bytes = read_optional_bytes(&meta_path)?;
        let commit_msg = format!("chore(release): {tag}");

        let state = rollback.insert(ReleaseRollbackState {
            repo_root: req.repo_root.clone(),
            orig_head,
            commit_msg: commit_msg.clone(),
            tag: tag.clone(),
            remote_name: remote_name.to_owned(),
            original_cargo: original_cargo_bytes,
            original_lock: original_lock_bytes,
            original_meta: original_meta_bytes,
            wrote_files: false,
            committed: false,
            created_local_tag: false,
            pushed_head: false,
        });

        if next_str != status.current_version {
            let original_cargo =
                std::str::from_utf8(&state.original_cargo).context("Cargo.toml 不是有效 UTF-8")?;
            let updated_cargo = replace_workspace_version(original_cargo, &next_str)?;
            log(LogLevel::Step, format!("更新 Cargo.toml 版本为 {next_ver}"));
            state.wrote_files = true;
            fs::write(&cargo_path, &updated_cargo)?;

            log(LogLevel::Info, "同步 Cargo.lock 工作区版本…".into());
            run_cmd(
                &req.repo_root,
                "cargo",
                &["update", "--workspace", "--offline"],
            )?;
        } else {
            log(
                LogLevel::Info,
                format!("Cargo.toml 版本仍为 {next_ver} 且内容未变，跳过版本重写与 cargo update"),
            );
        }

        let meta = ReleaseMeta {
            version: next_str.clone(),
            breaking_update: req.breaking_update,
            breaking_reason: if req.breaking_update && !req.breaking_reason.trim().is_empty() {
                Some(req.breaking_reason.trim().to_owned())
            } else {
                None
            },
            min_compatible_version: req.min_compatible_version.clone(),
            draft: req.draft_only,
            notes_md: req.notes_md.trim().to_owned(),
        };
        let mut meta_json = serde_json::to_string_pretty(&meta)?;
        meta_json.push('\n');
        if state.original_meta.as_deref() != Some(meta_json.as_bytes()) {
            log(LogLevel::Info, format!("写入 {RELEASE_META_FILENAME}"));
            state.wrote_files = true;
            write_release_meta(&req.repo_root, &meta)?;
        } else {
            log(
                LogLevel::Info,
                format!("{RELEASE_META_FILENAME} 内容无变化，跳过重写"),
            );
        }

        let preflight_passed = if req.run_preflight_checks {
            log(
                LogLevel::Step,
                format!("对候选版本 {tag} 执行门禁预检（{CI_PREFLIGHT_CHECKS}）"),
            );
            run_ci_preflight(&req.repo_root, &log)?;
            log(LogLevel::Success, "发布前门禁预检全部通过".into());
            true
        } else {
            false
        };

        let askpass = if req.push_to_remote {
            let session = match AskpassSession::start() {
                Ok(session) => Some(session),
                Err(err) => {
                    log(
                        LogLevel::Warn,
                        format!("警告：临时密码缓存启动失败，本次将逐次提示输入：{err:#}"),
                    );
                    None
                }
            };
            log(
                LogLevel::Info,
                format!("检查远程仓库 {remote_name} 是否已存在同名标签（若需认证将弹窗提示）…"),
            );
            let remote = run_git_remote_cmd(
                &req.repo_root,
                &[
                    "ls-remote",
                    "--tags",
                    remote_name,
                    &format!("refs/tags/{tag}"),
                ],
                session.as_ref(),
            )?;
            if !remote.trim().is_empty() {
                bail!("远程仓库 {remote_name} 已存在标签 {tag}，请先撤回或使用更高版本号");
            }
            session
        } else {
            None
        };

        if req.run_local_build_check {
            log(
                LogLevel::Step,
                "执行本地打包校验（scripts/build-release.ps1 -EmitManifest）…".into(),
            );
            let mut args = vec![
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                "scripts/build-release.ps1",
                "-Target",
                "all",
                "-Offline",
                "-EmitManifest",
            ];
            if preflight_passed {
                args.push("-SkipTests");
                log(
                    LogLevel::Info,
                    "工作区测试已通过，打包阶段复用本次门禁结果".into(),
                );
            }
            let output = run_capture_cmd(&req.repo_root, "pwsh", &args)?;
            if !output.status.success() {
                log_check_failure_output("test", &output, &log);
                log(LogLevel::Warn, format!("重跑命令：pwsh {}", args.join(" ")));
                bail!("本地打包校验失败（{}）", output.status);
            }
            log(LogLevel::Success, "本地打包校验完成".into());
        }

        if state.wrote_files {
            run_cmd(
                &req.repo_root,
                "git",
                &["add", "Cargo.toml", "Cargo.lock", RELEASE_META_FILENAME],
            )?;
        }

        if has_staged_release_changes(&req.repo_root)? {
            log(LogLevel::Step, format!("提交发布改动：{commit_msg}"));
            run_cmd(&req.repo_root, "git", &["commit", "-m", &commit_msg])?;
            state.committed = true;
        } else {
            log(
                LogLevel::Info,
                format!("发布文件无新改动，跳过重复提交，直接基于当前 HEAD 创建标签 {tag}"),
            );
            state.committed = false;
        }

        let tag_msg = if req.breaking_update {
            format!(
                "Nianova {tag} (Breaking Update)\n\n{}",
                req.breaking_reason.trim()
            )
        } else {
            format!("Nianova {tag}")
        };
        run_cmd(&req.repo_root, "git", &["tag", "-a", &tag, "-m", &tag_msg])?;
        state.created_local_tag = true;

        if req.push_to_remote {
            log(
                LogLevel::Step,
                format!("推送分支与标签 {tag} 到 {remote_name}…"),
            );
            run_git_remote_cmd(
                &req.repo_root,
                &["push", remote_name, "HEAD"],
                askpass.as_ref(),
            )?;
            state.pushed_head = true;
            run_git_remote_cmd(
                &req.repo_root,
                &["push", remote_name, &tag],
                askpass.as_ref(),
            )?;
            Ok(format!(
                "已推送 {tag} 到 {remote_name}，GitHub Actions 正在构建并先创建 Draft Release（{}）",
                if req.draft_only {
                    "完成后保留 Draft 等你手动发布"
                } else {
                    "全部产物校验通过后自动正式发布"
                }
            ))
        } else {
            let hint_remote = if remote_name.is_empty() {
                "<remote>"
            } else {
                remote_name
            };
            let local_desc = if state.committed {
                format!("已在本地提交并创建标签 {tag}")
            } else {
                format!("已基于当前 HEAD 创建本地标签 {tag}（无文件改动，未新建提交）")
            };
            Ok(format!(
                "{local_desc}（未推送，可执行 git push {hint_remote} HEAD && git push {hint_remote} {tag}）"
            ))
        }
    })();

    match result {
        Ok(msg) => {
            let _ = tx.try_send(WorkerMsg::Done(msg));
        }
        Err(err) => {
            let rollback_summary = rollback
                .as_ref()
                .map(|state| rollback_failed_release(state, &|m| log(LogLevel::Warn, m)))
                .unwrap_or_default();
            let message = if rollback_summary.is_empty() {
                format!("{err:#}")
            } else {
                format!("{err:#}\n{rollback_summary}")
            };
            let _ = tx.try_send(WorkerMsg::Failed(message));
        }
    }
}

pub fn rollback_release_tag(
    repo_root: &Path,
    remote_name: &str,
    raw_tag: &str,
    delete_remote: bool,
    tx: &Sender<WorkerMsg>,
) {
    let log = |msg: String| {
        let _ = tx.try_send(WorkerMsg::Log(LogLevel::Info, msg));
    };

    let result = (|| -> Result<String> {
        let tag = raw_tag.trim();
        if tag.is_empty() || !tag.starts_with('v') || parse_stable_version(tag).is_none() {
            bail!("请输入合法的标签名（例如 v0.3.0）");
        }
        log(format!("正在撤回本地标签 {tag}…"));
        let _ = run_cmd(repo_root, "git", &["tag", "-d", tag]);
        if delete_remote {
            let remote = remote_name.trim();
            if remote.is_empty() {
                bail!("未选择远程仓库，无法删除远程标签");
            }
            let askpass = AskpassSession::start().ok();
            log(format!("正在删除远程 {remote} 上的标签 {tag}…"));
            run_git_remote_cmd(
                repo_root,
                &["push", remote, &format!(":refs/tags/{tag}")],
                askpass.as_ref(),
            )?;
        }
        Ok(format!(
            "已撤回标签 {tag}{}；如 GitHub 上残留 Draft Release，可在 Releases 页面直接删除。",
            if delete_remote {
                format!("（含远程 {remote_name}）")
            } else {
                "（仅本地）".to_owned()
            }
        ))
    })();

    match result {
        Ok(msg) => {
            let _ = tx.try_send(WorkerMsg::Done(msg));
        }
        Err(err) => {
            let _ = tx.try_send(WorkerMsg::Failed(format!("{err:#}")));
        }
    }
}

pub fn open_github_url(url: &str) -> Result<()> {
    if !url.starts_with("https://github.com/") {
        bail!("拒绝打开非 GitHub 官方地址：{url}");
    }
    Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("打开浏览器失败：{url}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_runs_ci_commands_and_preserves_workspace_test_failure() {
        use std::{cell::RefCell, os::windows::process::ExitStatusExt, process::Output};

        assert_eq!(
            PREFLIGHT_COMMANDS
                .iter()
                .map(|args| args.join(" "))
                .collect::<Vec<_>>(),
            [
                "fmt --all -- --check",
                "clippy --locked --workspace --all-targets -- -D warnings",
                "test --locked --workspace",
            ]
        );

        let output = Output {
            status: std::process::ExitStatus::from_raw(101),
            stdout: b"test discovery::bare_exe_dedup ... FAILED\n\
                      test discovery::unrelated ... ok\n\
                      thread 'discovery::bare_exe_dedup' panicked at tests/phase_a.rs:620:5:\n\
                      bare exe should be removed by no-arg shortcut\n"
                .to_vec(),
            stderr: b"error: test failed, to rerun pass `-p nianova-platform --test phase_a`\n"
                .to_vec(),
        };
        let logs = RefCell::new(Vec::new());
        log_check_failure_output("test", &output, &|_, line| logs.borrow_mut().push(line));
        let output = logs.into_inner().join("\n");
        for diagnostic in [
            "discovery::bare_exe_dedup ... FAILED",
            "panicked at tests/phase_a.rs:620:5",
            "bare exe should be removed by no-arg shortcut",
            "-p nianova-platform --test phase_a",
        ] {
            assert!(
                output.contains(diagnostic),
                "missing diagnostic: {diagnostic}"
            );
        }
        assert!(!output.contains("discovery::unrelated"));
    }

    #[test]
    fn parse_and_replace_workspace_version_only_touches_workspace_package() {
        let sample = "[workspace]\r\nmembers = [\"a\"]\r\n\r\n[workspace.package]\r\nversion = \"0.2.0\"\r\nedition = \"2024\"\r\n\r\n[workspace.dependencies]\r\nversion = \"9.9.9\"\r\n";
        assert_eq!(parse_workspace_version(sample).unwrap(), "0.2.0");
        let updated = replace_workspace_version(sample, "0.3.0").unwrap();
        assert!(updated.contains("[workspace.package]\r\nversion = \"0.3.0\"\r\n"));
        assert!(updated.contains("[workspace.dependencies]\r\nversion = \"9.9.9\"\r\n"));
        assert!(replace_workspace_version(sample, "0.3.0-beta").is_err());
    }

    #[test]
    fn bump_validate_and_min_compat_rules() {
        assert_eq!(bump_version("0.2.0", BumpKind::Patch).unwrap(), "0.2.1");
        assert_eq!(bump_version("0.2.3", BumpKind::Minor).unwrap(), "0.3.0");
        assert_eq!(bump_version("0.2.3", BumpKind::Major).unwrap(), "1.0.0");
        assert!(validate_release_version("0.2.0", "0.2.1").is_ok());
        assert!(validate_release_version("0.2.0", "0.2.0").is_err());
        assert!(validate_release_version("0.2.0", "0.1.9").is_err());

        // Breaking raises min_compatible_version to new version automatically.
        assert_eq!(
            compute_effective_min_compat("0.3.0", true, "", Some("0.1.0")).unwrap(),
            Some("0.3.0".into())
        );
        // Non-breaking inherits previous min_compatible_version so skipped users still see breaking warning.
        assert_eq!(
            compute_effective_min_compat("0.3.1", false, "", Some("0.3.0")).unwrap(),
            Some("0.3.0".into())
        );
        // Explicit override cannot exceed new version.
        assert!(compute_effective_min_compat("0.3.0", false, "0.4.0", None).is_err());
        assert_eq!(
            compute_effective_min_compat("0.3.0", false, "0.2.0", Some("0.1.0")).unwrap(),
            Some("0.2.0".into())
        );
    }

    #[test]
    fn parse_remotes_and_derive_github_url() {
        let sample = "\
upstream\thttps://github.com/org/nianova-mirror.git (fetch)\n\
upstream\thttps://github.com/org/nianova-mirror.git (push)\n\
origin\tgit@github-ppixiu:ppixiu/nianova.git (fetch)\n\
origin\tgit@github-ppixiu:ppixiu/nianova.git (push)\n\
custom\tgit@gitlab.local:team/proj.git (push)\n";
        let remotes = parse_git_remotes(sample);
        assert_eq!(remotes.len(), 3);
        assert_eq!(default_remote_index(&remotes), 1);
        assert_eq!(remotes[1].name, "origin");
        assert_eq!(
            derive_github_repo_url(&remotes[0].push_url).as_deref(),
            Some("https://github.com/org/nianova-mirror")
        );
        assert_eq!(
            derive_github_repo_url(&remotes[1].push_url).as_deref(),
            Some("https://github.com/ppixiu/nianova")
        );
        assert_eq!(
            derive_github_repo_url("ssh://git@github.com/ppixiu/nianova.git").as_deref(),
            Some("https://github.com/ppixiu/nianova")
        );
        assert_eq!(derive_github_repo_url(&remotes[2].push_url), None);
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "nianova-release-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn init_temp_git_repo(dir: &Path, with_meta: bool) -> String {
        run_cmd(dir, "git", &["init"]).unwrap();
        run_cmd(dir, "git", &["config", "user.name", "Test User"]).unwrap();
        run_cmd(dir, "git", &["config", "user.email", "test@example.com"]).unwrap();
        run_cmd(dir, "git", &["config", "core.autocrlf", "false"]).unwrap();
        fs::write(dir.join("Cargo.toml"), "version = \"0.2.0\"\n").unwrap();
        fs::write(dir.join("Cargo.lock"), "lock = 1\n").unwrap();
        if with_meta {
            fs::write(dir.join(RELEASE_META_FILENAME), "{\"version\":\"0.2.0\"}\n").unwrap();
        }
        run_cmd(dir, "git", &["add", "."]).unwrap();
        run_cmd(dir, "git", &["commit", "-m", "init"]).unwrap();
        run_cmd(dir, "git", &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned()
    }

    #[test]
    fn restore_release_files_restores_existing_and_removes_new_meta() {
        let dir = TempDirGuard::new("restore");
        let orig_head = init_temp_git_repo(&dir.0, false);

        fs::write(dir.0.join("Cargo.toml"), "version = \"0.3.0\"\n").unwrap();
        fs::write(dir.0.join("Cargo.lock"), "lock = 2\n").unwrap();
        fs::write(
            dir.0.join(RELEASE_META_FILENAME),
            "{\"version\":\"0.3.0\"}\n",
        )
        .unwrap();
        run_cmd(
            &dir.0,
            "git",
            &["add", "Cargo.toml", "Cargo.lock", RELEASE_META_FILENAME],
        )
        .unwrap();

        let state = ReleaseRollbackState {
            repo_root: dir.0.clone(),
            orig_head,
            commit_msg: "chore(release): v0.3.0".into(),
            tag: "v0.3.0".into(),
            remote_name: "origin".into(),
            original_cargo: b"version = \"0.2.0\"\n".to_vec(),
            original_lock: Some(b"lock = 1\n".to_vec()),
            original_meta: None,
            wrote_files: true,
            committed: false,
            created_local_tag: false,
            pushed_head: false,
        };
        let summary = rollback_failed_release(&state, &|_| {});
        assert!(summary.contains("自动撤回完成"));
        assert_eq!(
            fs::read_to_string(dir.0.join("Cargo.toml")).unwrap(),
            "version = \"0.2.0\"\n"
        );
        assert_eq!(
            fs::read_to_string(dir.0.join("Cargo.lock")).unwrap(),
            "lock = 1\n"
        );
        assert!(!dir.0.join(RELEASE_META_FILENAME).exists());
        assert!(
            run_cmd(&dir.0, "git", &["status", "--porcelain"])
                .unwrap()
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn rollback_failed_release_handles_commit_tag_and_pushed_head() {
        // Case 1: local commit + tag created, push HEAD failed -> reset commit and remove tag.
        let dir = TempDirGuard::new("rb-local");
        let orig_head = init_temp_git_repo(&dir.0, true);
        let original_cargo = fs::read(dir.0.join("Cargo.toml")).unwrap();
        let original_lock = fs::read(dir.0.join("Cargo.lock")).unwrap();
        let original_meta = fs::read(dir.0.join(RELEASE_META_FILENAME)).unwrap();

        fs::write(dir.0.join("Cargo.toml"), "version = \"0.3.0\"\n").unwrap();
        fs::write(dir.0.join("Cargo.lock"), "lock = 2\n").unwrap();
        fs::write(
            dir.0.join(RELEASE_META_FILENAME),
            "{\"version\":\"0.3.0\"}\n",
        )
        .unwrap();
        run_cmd(
            &dir.0,
            "git",
            &["add", "Cargo.toml", "Cargo.lock", RELEASE_META_FILENAME],
        )
        .unwrap();
        run_cmd(&dir.0, "git", &["commit", "-m", "chore(release): v0.3.0"]).unwrap();
        run_cmd(
            &dir.0,
            "git",
            &["tag", "-a", "v0.3.0", "-m", "Nianova v0.3.0"],
        )
        .unwrap();

        let local_state = ReleaseRollbackState {
            repo_root: dir.0.clone(),
            orig_head: orig_head.clone(),
            commit_msg: "chore(release): v0.3.0".into(),
            tag: "v0.3.0".into(),
            remote_name: "origin".into(),
            original_cargo: original_cargo.clone(),
            original_lock: Some(original_lock.clone()),
            original_meta: Some(original_meta.clone()),
            wrote_files: true,
            committed: true,
            created_local_tag: true,
            pushed_head: false,
        };
        let summary = rollback_failed_release(&local_state, &|_| {});
        assert!(summary.contains("已删除本地标签 v0.3.0"));
        assert!(summary.contains("已回退本地发布提交"));
        assert_eq!(
            run_cmd(&dir.0, "git", &["rev-parse", "HEAD"])
                .unwrap()
                .trim(),
            orig_head
        );
        assert!(
            run_cmd(&dir.0, "git", &["tag", "-l", "v0.3.0"])
                .unwrap()
                .trim()
                .is_empty()
        );
        assert_eq!(fs::read(dir.0.join("Cargo.toml")).unwrap(), original_cargo);
        assert_eq!(
            fs::read(dir.0.join(RELEASE_META_FILENAME)).unwrap(),
            original_meta
        );
        assert!(
            run_cmd(&dir.0, "git", &["status", "--porcelain"])
                .unwrap()
                .trim()
                .is_empty()
        );

        // Case 2: HEAD already pushed, tag push failed -> remove local tag only, keep commit.
        fs::write(dir.0.join("Cargo.toml"), "version = \"0.3.0\"\n").unwrap();
        run_cmd(&dir.0, "git", &["add", "Cargo.toml"]).unwrap();
        run_cmd(&dir.0, "git", &["commit", "-m", "chore(release): v0.3.0"]).unwrap();
        let release_head = run_cmd(&dir.0, "git", &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned();
        run_cmd(
            &dir.0,
            "git",
            &["tag", "-a", "v0.3.0", "-m", "Nianova v0.3.0"],
        )
        .unwrap();

        let pushed_state = ReleaseRollbackState {
            pushed_head: true,
            ..local_state
        };
        let summary = rollback_failed_release(&pushed_state, &|_| {});
        assert!(summary.contains("已删除本地标签 v0.3.0"));
        assert!(summary.contains("未执行强推回退"));
        assert_eq!(
            run_cmd(&dir.0, "git", &["rev-parse", "HEAD"])
                .unwrap()
                .trim(),
            release_head
        );
        assert!(
            run_cmd(&dir.0, "git", &["tag", "-l", "v0.3.0"])
                .unwrap()
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn rollback_refuses_reset_when_head_is_unexpected_commit() {
        let dir = TempDirGuard::new("rb-guard");
        let orig_head = init_temp_git_repo(&dir.0, true);
        fs::write(dir.0.join("other.txt"), "unrelated\n").unwrap();
        run_cmd(&dir.0, "git", &["add", "other.txt"]).unwrap();
        run_cmd(&dir.0, "git", &["commit", "-m", "unrelated change"]).unwrap();
        let unrelated_head = run_cmd(&dir.0, "git", &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned();

        let state = ReleaseRollbackState {
            repo_root: dir.0.clone(),
            orig_head,
            commit_msg: "chore(release): v0.3.0".into(),
            tag: "v0.3.0".into(),
            remote_name: "origin".into(),
            original_cargo: Vec::new(),
            original_lock: None,
            original_meta: None,
            wrote_files: true,
            committed: true,
            created_local_tag: false,
            pushed_head: false,
        };
        let summary = rollback_failed_release(&state, &|_| {});
        assert!(summary.contains("跳过 git reset --hard"));
        assert_eq!(
            run_cmd(&dir.0, "git", &["rev-parse", "HEAD"])
                .unwrap()
                .trim(),
            unrelated_head
        );
    }

    #[test]
    fn validate_release_version_with_mode_covers_all_branches() {
        // next < cur must fail regardless of allow_current_untagged.
        assert!(validate_release_version_with_mode("0.4.0", "0.3.9", false).is_err());
        assert!(validate_release_version_with_mode("0.4.0", "0.3.9", true).is_err());

        // next == cur is only allowed in untagged continuation mode.
        assert!(validate_release_version_with_mode("0.4.0", "0.4.0", false).is_err());
        let same = validate_release_version_with_mode("0.4.0", "0.4.0", true).unwrap();
        assert_eq!(same, Version::parse("0.4.0").unwrap());

        // next > cur is always allowed.
        for allow in [false, true] {
            let patch = validate_release_version_with_mode("0.4.0", "0.4.1", allow).unwrap();
            assert_eq!(patch, Version::parse("0.4.1").unwrap());
            let minor = validate_release_version_with_mode("0.4.0", "0.5.0", allow).unwrap();
            assert_eq!(minor, Version::parse("0.5.0").unwrap());
        }
    }

    fn init_untagged_040_repo(dir: &Path) -> (String, ReleaseMeta) {
        run_cmd(dir, "git", &["init", "-b", "main"]).unwrap();
        run_cmd(dir, "git", &["config", "user.name", "Test User"]).unwrap();
        run_cmd(dir, "git", &["config", "user.email", "test@example.com"]).unwrap();
        run_cmd(dir, "git", &["config", "core.autocrlf", "false"]).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[workspace.package]\nversion = \"0.4.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let meta = ReleaseMeta {
            version: "0.4.0".into(),
            breaking_update: false,
            breaking_reason: None,
            min_compatible_version: None,
            draft: false,
            notes_md: String::new(),
        };
        write_release_meta(dir, &meta).unwrap();
        run_cmd(dir, "git", &["add", "."]).unwrap();
        run_cmd(dir, "git", &["commit", "-m", "chore(release): v0.4.0"]).unwrap();
        let head = run_cmd(dir, "git", &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned();
        (head, meta)
    }

    fn collect_worker_msgs(rx: &async_channel::Receiver<WorkerMsg>) -> Vec<WorkerMsg> {
        let mut msgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            msgs.push(msg);
        }
        msgs
    }

    #[test]
    fn untagged_continuation_e2e_skips_commit_and_creates_tag() {
        let dir = TempDirGuard::new("continue-e2e");
        let (orig_head, meta) = init_untagged_040_repo(&dir.0);

        let before = inspect_repo(&dir.0).unwrap();
        assert_eq!(before.current_version, "0.4.0");
        assert!(!before.current_version_tagged);
        assert!(before.dirty_files.is_empty());
        assert_eq!(before.prev_meta.as_ref(), Some(&meta));

        let (tx, rx) = async_channel::unbounded();
        execute_release(
            ReleaseRequest {
                repo_root: dir.0.clone(),
                current_version: "0.4.0".into(),
                new_version: "0.4.0".into(),
                remote_name: "origin".into(),
                breaking_update: meta.breaking_update,
                breaking_reason: meta.breaking_reason.clone().unwrap_or_default(),
                min_compatible_version: meta.min_compatible_version.clone(),
                draft_only: meta.draft,
                notes_md: meta.notes_md.clone(),
                push_to_remote: false,
                run_local_build_check: false,
                allow_non_main: false,
                allow_current_untagged: true,
                run_preflight_checks: false,
            },
            &tx,
        );

        let msgs = collect_worker_msgs(&rx);
        assert!(
            msgs.iter().any(|m| matches!(m, WorkerMsg::Done(_))),
            "expected Done, got {msgs:?}"
        );
        assert!(
            !msgs.iter().any(|m| matches!(m, WorkerMsg::Failed(_))),
            "unexpected Failed: {msgs:?}"
        );

        let head_after = run_cmd(&dir.0, "git", &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(head_after, orig_head, "must not create an extra commit");
        assert_eq!(
            run_cmd(&dir.0, "git", &["rev-list", "--count", "HEAD"])
                .unwrap()
                .trim(),
            "1"
        );
        assert_eq!(
            run_cmd(&dir.0, "git", &["rev-parse", "v0.4.0^{}"])
                .unwrap()
                .trim(),
            orig_head
        );

        let after = inspect_repo(&dir.0).unwrap();
        assert!(after.current_version_tagged);
        assert!(after.dirty_files.is_empty());
    }

    #[test]
    fn untagged_continuation_tag_only_push_failure_keeps_head_and_removes_tag() {
        let dir = TempDirGuard::new("continue-push-fail");
        let (orig_head, meta) = init_untagged_040_repo(&dir.0);

        let remote_dir = TempDirGuard::new("bare-remote");
        run_cmd(&remote_dir.0, "git", &["init", "--bare"]).unwrap();
        let hook_path = remote_dir.0.join("hooks").join("pre-receive");
        fs::write(
            &hook_path,
            "#!/bin/sh\necho 'rejected by test hook' >&2\nexit 1\n",
        )
        .unwrap();
        let remote_path = remote_dir.0.to_string_lossy().replace('\\', "/");
        run_cmd(&dir.0, "git", &["remote", "add", "origin", &remote_path]).unwrap();

        let status = inspect_repo(&dir.0).unwrap();
        assert!(!status.current_version_tagged);
        assert!(status.dirty_files.is_empty());

        let (tx, rx) = async_channel::unbounded();
        execute_release(
            ReleaseRequest {
                repo_root: dir.0.clone(),
                current_version: "0.4.0".into(),
                new_version: "0.4.0".into(),
                remote_name: "origin".into(),
                breaking_update: meta.breaking_update,
                breaking_reason: meta.breaking_reason.clone().unwrap_or_default(),
                min_compatible_version: meta.min_compatible_version.clone(),
                draft_only: meta.draft,
                notes_md: meta.notes_md.clone(),
                push_to_remote: true,
                run_local_build_check: false,
                allow_non_main: false,
                allow_current_untagged: true,
                run_preflight_checks: false,
            },
            &tx,
        );

        let msgs = collect_worker_msgs(&rx);
        assert!(
            msgs.iter().any(|m| matches!(m, WorkerMsg::Failed(_))),
            "expected Failed on push rejection, got {msgs:?}"
        );
        assert!(!msgs.iter().any(|m| matches!(m, WorkerMsg::Done(_))));

        assert_eq!(
            run_cmd(&dir.0, "git", &["rev-parse", "HEAD"])
                .unwrap()
                .trim(),
            orig_head,
            "HEAD must remain untouched when tag-only release push fails"
        );
        assert!(
            run_cmd(&dir.0, "git", &["tag", "-l", "v0.4.0"])
                .unwrap()
                .trim()
                .is_empty(),
            "local tag v0.4.0 must be deleted during rollback"
        );
        assert!(
            run_cmd(&dir.0, "git", &["status", "--porcelain"])
                .unwrap()
                .trim()
                .is_empty(),
            "working tree must be clean after rollback"
        );
        assert!(
            run_cmd(&remote_dir.0, "git", &["tag", "-l"])
                .unwrap()
                .trim()
                .is_empty()
        );
    }
}
