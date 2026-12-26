//! Embed the source commit that `--version` reports (vikunja #1764).
//!
//! A build that sets `DAIMONOS_SOURCE_COMMIT` (release.yml, Dockerfile) decides
//! the value. Any other build asks git, and adds `-dirty` when a build input
//! has an uncommitted change. When git gives no answer for exactly this source
//! tree, nothing is embedded and `--version` reports `unknown`: a wrong commit
//! is worse than none.

use std::path::Path;
use std::process::Command;

const VARIABLE: &str = "DAIMONOS_SOURCE_COMMIT";

/// The files that decide what the binary contains. A change to one of them
/// recompiles the crate anyway, so only these make a build `-dirty`. A change
/// to a document or a test causes no rebuild.
const INPUTS: [&str; 7] = [
    "build.rs",
    "Cargo.toml",
    "Cargo.lock",
    "daimonos.default.toml",
    "prompts",
    "rust-toolchain.toml",
    "src",
];

fn main() {
    println!("cargo:rerun-if-env-changed={VARIABLE}");
    watch_inputs();

    // An empty value counts as absent, as an unset CI variable gives one.
    let supplied = std::env::var(VARIABLE).unwrap_or_default();
    let commit = if supplied.is_empty() {
        commit_from_git()
    } else {
        assert!(
            is_commit_id(&supplied),
            "{VARIABLE} must be a full lowercase commit ID, not '{supplied}'"
        );
        Some(supplied)
    };
    if let Some(commit) = commit {
        println!("cargo:rustc-env={VARIABLE}={commit}");
    }
}

/// Watch only paths that exist: cargo reruns a script on every build for a
/// watched path that is missing.
fn watch_inputs() {
    for path in INPUTS.iter().filter(|path| Path::new(path).exists()) {
        println!("cargo:rerun-if-changed={path}");
    }
}

/// `git` in the package directory, which cargo makes the current directory.
/// `None` when git is missing, fails, or refuses the repository.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        // A git hook sets these for its own repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    Some(text.trim_end().to_string())
}

fn commit_from_git() -> Option<String> {
    // Sources that were unpacked inside another repository are not a commit of
    // that repository.
    let top = git(&["rev-parse", "--show-toplevel"])?;
    let here = std::env::var_os("CARGO_MANIFEST_DIR")?;
    if Path::new(&top).canonicalize().ok()? != Path::new(&here).canonicalize().ok()? {
        return None;
    }

    // HEAD changes on a checkout, and its reflog also on a commit. Without a
    // reflog the watched path is missing, so each build asks git again: slow,
    // but never an old commit.
    for name in ["HEAD", "logs/HEAD"] {
        let path = git(&["rev-parse", "--git-path", name])?;
        println!("cargo:rerun-if-changed={path}");
    }

    let head = git(&["rev-parse", "--verify", "HEAD"]).filter(|id| is_commit_id(id))?;
    let mut status = vec!["status", "--porcelain", "--"];
    status.extend(INPUTS);
    let dirty = !git(&status)?.is_empty();
    Some(if dirty { format!("{head}-dirty") } else { head })
}

/// A full SHA-1 or SHA-256 object ID.
fn is_commit_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
