use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/icons");
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let icons_dir = manifest_dir.join("assets").join("icons");
    if let Ok(entries) = std::fs::read_dir(&icons_dir) {
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("ico" | "rc")
                )
            })
            .collect();
        paths.sort();
        for path in paths {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let rc_path = icons_dir.join("icons.rc");
    let app_ico = icons_dir.join("app.ico");
    if !rc_path.exists() || !app_ico.exists() {
        // Icons have not been generated yet (run scripts/generate_icons.ps1).
        return;
    }
    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found; skipping Windows icon resource embedding");
        return;
    };
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let res_path = out_dir.join("stanish_view_icons.res");
    let status = Command::new(&rc_exe)
        .current_dir(&icons_dir)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status();
    match status {
        Ok(exit) if exit.success() => {
            println!(
                "cargo:rustc-link-arg-bin=stanish-view={}",
                res_path.display()
            );
        }
        Ok(exit) => {
            println!(
                "cargo:warning=rc.exe exited with {exit}; skipping Windows icon resource embedding"
            );
        }
        Err(err) => {
            println!(
                "cargo:warning=failed to run rc.exe ({err}); skipping Windows icon resource embedding"
            );
        }
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    // 1. Check PATH first (e.g. Developer Command Prompt / CI).
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // 2. Scan standard Windows 10/11 SDK locations (newest version first).
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(kits_root)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    for version_dir in versions.into_iter().rev() {
        let candidate = version_dir.join("x64").join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
