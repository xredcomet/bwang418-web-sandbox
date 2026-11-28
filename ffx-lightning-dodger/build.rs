fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=app.rc");

    #[cfg(target_os = "windows")]
    embed_windows_manifest();

    #[cfg(not(target_os = "windows"))]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            embed_cross_windows_manifest();
        }
    }
}

#[cfg(target_os = "windows")]
fn embed_windows_manifest() {
    match embed_resource::compile("app.rc", embed_resource::NONE) {
        embed_resource::CompilationResult::Ok => {}
        embed_resource::CompilationResult::Failed(err) => {
            println!("cargo:warning=Failed to embed app.manifest via app.rc: {err}");
        }
        embed_resource::CompilationResult::NotAttempted(reason) => {
            println!("cargo:warning=Manifest embedding skipped: {reason}");
        }
        embed_resource::CompilationResult::NotWindows => {}
    }
}

#[cfg(not(target_os = "windows"))]
fn embed_cross_windows_manifest() {
    use std::path::PathBuf;
    use std::process::Command;

    let out_dir = match std::env::var("OUT_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => return,
    };
    let obj_path = out_dir.join("app_manifest.o");

    let windres_candidates = [
        "x86_64-w64-mingw32-windres",
        "llvm-windres",
        "llvm-windres-14",
        "windres",
    ];

    for tool in windres_candidates {
        let status = Command::new(tool)
            .args([
                "-O",
                "coff",
                "-i",
                "app.rc",
                "-o",
                &obj_path.to_string_lossy(),
            ])
            .status();
        if let Ok(s) = status
            && s.success()
        {
            println!("cargo:rustc-link-arg={}", obj_path.display());
            return;
        }
    }

    println!(
        "cargo:warning=No Windows resource compiler (windres/llvm-windres) found for cross-build; skipping app.manifest embedding (runtime SetProcessDpiAwarenessContext still active)."
    );
}
