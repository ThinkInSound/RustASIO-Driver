//! Stamps the DLL with its git identity so the control panel can answer
//! "which build am I actually running?" — the installed Program Files copy
//! and a dev build in target\release are otherwise indistinguishable.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let hash = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "nogit".into());
    let dirty = git(&["status", "--porcelain"])
        .map(|s| if s.is_empty() { "" } else { "+" })
        .unwrap_or("?");
    println!("cargo:rustc-env=BUILD_ID={hash}{dirty}");
    // Re-stamp when the checked-out commit moves; the dirty flag refreshes
    // on any rebuild anyway since build.rs reruns with the crate.
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=src");
}
