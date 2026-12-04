#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// The repository root of this checkout (the worktree).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// The crontab corpus: $TICK_CORPUS, else planning/corpus/crontab in this checkout, else
/// in the main checkout (planning/ is git-ignored, so worktrees do not have it). `None`
/// if there is none.
pub fn corpus_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("TICK_CORPUS").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let rel = Path::new("planning/corpus/crontab");
    let local = repo_root().join(rel);
    if local.is_dir() {
        return Some(local);
    }
    // The main checkout is the parent of the common git directory.
    let out = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(repo_root())
        .output()
        .ok()?;
    let common = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    let main = common.parent()?.join(rel);
    main.is_dir().then_some(main)
}

/// The corpus files (*.txt), sorted.
pub fn corpus_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "txt"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}
