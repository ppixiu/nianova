//! Standalone visual release manager for Nianova developers.
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod repo;
mod ui;

use std::io::Write as _;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Invoked by Git/OpenSSH via `GIT_ASKPASS` / `SSH_ASKPASS` when pushing requires auth.
    if args.first().map(String::as_str) == Some("--askpass") {
        let prompt = args
            .get(1)
            .cloned()
            .unwrap_or_else(|| "请输入远程仓库密码或密钥口令：".to_owned());
        return match ui::run_askpass_gui(prompt) {
            Some(secret) => {
                let mut out = std::io::stdout();
                if writeln!(out, "{secret}").is_ok() && out.flush().is_ok() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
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
