use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Capture's GPUI toolbar and native accessibility callbacks share the UI stack.
        // Reserve more virtual address space for nested callbacks in unoptimized builds.
        println!("cargo:rustc-link-arg-bin=nianova-app=/STACK:8388608");
    }

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/icons/nianova.ico");

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));

    let ico_raw = manifest_dir
        .join("..")
        .join("..")
        .join("assets")
        .join("icons")
        .join("nianova.ico");
    let ico_abs = fs::canonicalize(&ico_raw)
        .unwrap_or_else(|err| panic!("failed to locate app icon at {}: {err}", ico_raw.display()));
    let ico_path = strip_verbatim_prefix(&ico_abs);
    if !ico_path.is_file() {
        panic!("app icon is missing or not a file: {}", ico_path.display());
    }

    let escaped_ico = escape_rc_string(&ico_path);
    let rc_content = format!("1 ICON \"{escaped_ico}\"\n");
    let rc_path = out_dir.join("nianova.rc");
    let res_path = out_dir.join("nianova.res");
    fs::write(&rc_path, rc_content).unwrap_or_else(|err| {
        panic!(
            "failed to write resource script {}: {err}",
            rc_path.display()
        )
    });

    let arch_dir = target_sdk_arch_dir();
    let rc_exe = find_rc_exe(arch_dir).unwrap_or_else(|| {
        panic!(
            "could not locate Windows SDK rc.exe for architecture '{arch_dir}' on PATH or under Windows Kits\\10\\bin"
        )
    });

    let output = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .unwrap_or_else(|err| panic!("failed to execute {}: {err}", rc_exe.display()));

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "rc.exe failed (exit {:?}):\nstdout: {stdout}\nstderr: {stderr}",
            output.status.code()
        );
    }

    if !res_path.is_file() {
        panic!(
            "rc.exe succeeded but did not produce expected resource file: {}",
            res_path.display()
        );
    }

    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn escape_rc_string(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', r"\\")
        .replace('"', r#"\""#)
}

fn target_sdk_arch_dir() -> &'static str {
    match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    }
}

fn find_rc_exe(arch_dir: &str) -> Option<PathBuf> {
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let pf86 = env::var_os("ProgramFiles(x86)")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    let kits_bin = pf86.join("Windows Kits").join("10").join("bin");
    let entries = fs::read_dir(&kits_bin).ok()?;

    let mut candidates: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let dir_path = entry.path();
        if !dir_path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(version) = parse_sdk_version(&name_str) else {
            continue;
        };
        let rc_candidate = dir_path.join(arch_dir).join("rc.exe");
        if rc_candidate.is_file() {
            candidates.push((version, rc_candidate));
        }
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, path)| path)
}

fn parse_sdk_version(raw: &str) -> Option<Vec<u64>> {
    if raw.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in raw.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse::<u64>().ok()?);
    }
    Some(parts)
}
