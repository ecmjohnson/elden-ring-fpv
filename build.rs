//! Generates the build string shown in libfpv's About tab and the DLL's
//! VERSIONINFO resource from the same values, so they never disagree
//! (libfpv's docs/INTEGRATION.md, "Version info in the binaries"). The mod
//! has no version number of its own (libfpv's rule for integrations):
//! the CI run number (`build-<n>`, `dev` for a local build) orders the
//! builds and the commit says what was built.

use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let commit = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "nogit".into());
    // Untracked files don't make a build dirty; changes to tracked ones do.
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let build_number: u32 = std::env::var("ERFPV_BUILD_NUMBER")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let label = if build_number > 0 { format!("build-{build_number}") } else { "dev".to_string() };
    let build = format!("{label} ({commit}{}) for eldenring.exe 2.7.2.0", if dirty { ", dirty" } else { "" });

    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(
        out.join("build_info.rs"),
        format!(
            "pub const MOD_BUILD: &str = {build:?};\n\
             pub const MOD_COMMIT: &str = {commit:?};\n"
        ),
    )
    .unwrap();

    // FILEVERSION takes four numbers: the build number first, 0 locally.
    let defines = [
        format!("MOD_FILEVERSION={},0,0,0", build_number.min(65535)),
        format!("MOD_BUILD=\"{build}\""),
    ];
    embed_resource::compile("res/version.rc", &defines)
        .manifest_optional()
        .unwrap();

    println!("cargo:rerun-if-changed=res/version.rc");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=ERFPV_BUILD_NUMBER");
    // A new commit or a checkout changes the build string.
    for p in [".git/HEAD", ".git/index"] {
        if std::path::Path::new(p).exists() {
            println!("cargo:rerun-if-changed={p}");
        }
    }
}
