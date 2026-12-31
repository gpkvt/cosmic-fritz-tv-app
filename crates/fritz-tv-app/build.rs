use std::{
    env,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn source_revision() -> Option<String> {
    env::var("GITHUB_SHA")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        })
        .filter(|revision| !revision.is_empty())
}

fn main() {
    println!("cargo:rerun-if-env-changed=COSMIC_TV_BUILD_ID");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=GITHUB_RUN_ID");
    println!("cargo:rerun-if-env-changed=GITHUB_RUN_ATTEMPT");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads");
    println!("cargo:rerun-if-changed=.git/packed-refs");

    let serial = env::var("GITHUB_RUN_ID")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|run_id| {
            let attempt = env::var("GITHUB_RUN_ATTEMPT").unwrap_or_else(|_| "1".into());
            format!("b{run_id}a{attempt}")
        })
        .unwrap_or_else(|| {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            format!("b{timestamp}")
        });
    let build_id = env::var("COSMIC_TV_BUILD_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            source_revision()
                .map(|revision| format!("g{}.{}", &revision[..revision.len().min(12)], serial))
        })
        .unwrap_or_else(|| format!("local.{serial}"));

    let safe_id: String = build_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    println!("cargo:rustc-env=COSMIC_TV_BUILD_ID={safe_id}");
}
