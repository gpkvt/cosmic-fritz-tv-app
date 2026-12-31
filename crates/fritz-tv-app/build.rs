use std::{env, process::Command, time::{SystemTime, UNIX_EPOCH}};

fn main() {
    println!("cargo:rerun-if-env-changed=COSMIC_TV_BUILD_ID");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-changed=.git/HEAD");

    let build_id = env::var("COSMIC_TV_BUILD_ID")
        .ok()
        .or_else(|| env::var("GITHUB_SHA").ok().map(|sha| format!("g{}", &sha[..sha.len().min(12)])))
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| format!("g{}", String::from_utf8_lossy(&output.stdout).trim()))
        })
        .unwrap_or_else(|| {
            let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)
                .unwrap_or_default().as_secs();
            format!("local-{timestamp}")
        });

    let safe_id: String = build_id.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-') { ch } else { '-' })
        .collect();
    println!("cargo:rustc-env=COSMIC_TV_BUILD_ID={safe_id}");
}
