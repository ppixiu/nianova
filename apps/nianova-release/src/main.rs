//! Standalone visual release manager for Nianova developers.
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod askpass;
mod repo;
mod ui;

use std::io::Write as _;
use std::process::ExitCode;

use askpass::{AskpassClientConfig, CacheLookup};

const DEFAULT_ASKPASS_PROMPT: &str = "请输入远程仓库密码或密钥口令：";

/// Detects whether this process was launched by Git/OpenSSH as an askpass helper
/// (which calls `<exe> "<prompt>"` without custom flags) or explicitly with `--askpass`.
fn resolve_askpass_prompt(args: &[String], env_askpass: bool) -> Option<String> {
    if args.first().map(String::as_str) == Some("--askpass") {
        return Some(
            args.get(1)
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| DEFAULT_ASKPASS_PROMPT.to_owned()),
        );
    }
    if env_askpass {
        return Some(
            args.first()
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| DEFAULT_ASKPASS_PROMPT.to_owned()),
        );
    }
    // Fallback in case an SSH/Git wrapper strips custom environment variables while passing the prompt.
    if args.len() == 1 && !args[0].starts_with('-') && !args[0].trim().is_empty() {
        return Some(args[0].clone());
    }
    None
}

fn write_secret_and_exit(secret: &str) -> ExitCode {
    let mut out = std::io::stdout();
    if writeln!(out, "{secret}").is_ok() && out.flush().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env_askpass = std::env::var(askpass::ASKPASS_ENV_FLAG).ok().as_deref() == Some("1");

    // Invoked by Git/OpenSSH via `GIT_ASKPASS` / `SSH_ASKPASS` when pushing requires auth.
    if let Some(prompt) = resolve_askpass_prompt(&args, env_askpass) {
        let cache_client = AskpassClientConfig::from_env();
        let mut is_retry = false;
        if let Some(client) = cache_client.as_ref() {
            match client.try_get_cached(&prompt) {
                CacheLookup::Hit(secret) => return write_secret_and_exit(&secret),
                CacheLookup::Miss { retry } => is_retry = retry,
            }
        }
        return match ui::run_askpass_gui(prompt, cache_client.is_some(), is_retry) {
            Some(reply) => {
                if reply.remember
                    && let Some(client) = cache_client.as_ref()
                {
                    client.store_secret(&reply.prompt, &reply.secret);
                }
                write_secret_and_exit(&reply.secret)
            }
            None => ExitCode::FAILURE,
        };
    }

    let smoke_test = args.iter().any(|arg| arg == "--smoke-test");
    let root = match repo::find_repo_root() {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    let status = match repo::inspect_repo(&root) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    ui::run_release_gui(status, smoke_test);
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_askpass_prompt_handles_git_ssh_and_cli_invocations() {
        assert_eq!(resolve_askpass_prompt(&[], false), None);
        assert_eq!(
            resolve_askpass_prompt(&["--smoke-test".into()], false),
            None
        );
        assert_eq!(
            resolve_askpass_prompt(&["--askpass".into(), "Passphrase:".into()], false),
            Some("Passphrase:".into())
        );
        assert_eq!(
            resolve_askpass_prompt(&["--askpass".into()], false),
            Some(DEFAULT_ASKPASS_PROMPT.into())
        );
        assert_eq!(
            resolve_askpass_prompt(&["Enter passphrase for key:".into()], true),
            Some("Enter passphrase for key:".into())
        );
        assert_eq!(
            resolve_askpass_prompt(&[], true),
            Some(DEFAULT_ASKPASS_PROMPT.into())
        );
        assert_eq!(
            resolve_askpass_prompt(&["Enter passphrase for key:".into()], false),
            Some("Enter passphrase for key:".into())
        );
    }
}
