//! The repo map behind `RepoMap`: a compact, ranked outline of a workspace's source, to orient
//! the agent before it has read a file (#8).
//!
//! Every backend finds the files the same way ([`collect`], through its own confined listing and
//! reading) and builds the map the same way ([`build`]), so a map is the same wherever it runs.
//! tree-sitter parses each file, and the grammar's own tags query says what it defines and what
//! it refers to; a definition ranks by how many other files refer to its name.

mod langs;
mod outline;
mod render;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use nixxa_contracts::{DirEntry, Outcome, glob_matches};

use langs::Lang;
pub(crate) use render::build;

/// The most source files one map reads.
const MAX_FILES: usize = 2_000;
/// The biggest source file the map reads.
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// The most text one map reads.
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// Directories of other people's code and build output, which no map is about.
const SKIPPED_DIRS: [&str; 7] = ["node_modules", "target", "vendor", "dist", "build", "__pycache__", "venv"];

/// How a backend lists and reads the workspace, confined to it like every action.
#[async_trait]
pub(crate) trait Tree: Send + Sync {
    /// The entries of a workspace-relative directory (`""` is the root), or `None` if it can't be
    /// listed.
    async fn list(&self, dir: &str) -> Option<Vec<DirEntry>>;
    /// The text of a workspace-relative file, or `None` if it can't be read.
    async fn read(&self, path: &str) -> Option<String>;
}

fn skipped_dir(name: &str) -> bool {
    name.starts_with('.') || SKIPPED_DIRS.contains(&name)
}

/// Whether the map reads a file: source in a language it knows, outside the skipped directories
/// and hidden names, and not left out by the caller.
pub(crate) fn wanted(path: &str, exclude: &[String]) -> bool {
    Lang::of_path(path).is_some()
        && path.split('/').all(|part| !skipped_dir(part))
        && !exclude.iter().any(|glob| glob_matches(glob, path))
}

/// The source files of a workspace with their text, in a fixed order, up to the map's limits.
pub(crate) async fn collect(tree: &dyn Tree, exclude: &[String]) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut total = 0;
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let Some(mut entries) = tree.list(&dir).await else { continue };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            let path = if dir.is_empty() { entry.name.clone() } else { format!("{dir}/{}", entry.name) };
            if exclude.iter().any(|glob| glob_matches(glob, &path)) {
                continue;
            }
            if entry.is_dir {
                if !skipped_dir(&entry.name) {
                    pending.push(path);
                }
                continue;
            }
            if !wanted(&path, exclude) || entry.size.is_some_and(|size| size > MAX_FILE_BYTES) {
                continue;
            }
            if found.len() >= MAX_FILES || total >= MAX_TOTAL_BYTES {
                return found;
            }
            if let Some(text) = tree.read(&path).await {
                total += text.len();
                found.push((path, text));
            }
        }
    }
    found
}

/// The answer to `RepoMap` for the workspace behind `tree`.
pub(crate) async fn run(tree: &dyn Tree, budget: u32, exclude: &[String]) -> Outcome {
    if budget == 0 {
        return refused();
    }
    outline_of(collect(tree, exclude).await, budget).await
}

/// The answer to `RepoMap` for files a backend already holds.
pub(crate) async fn outline_of(files: Vec<(String, String)>, budget: u32) -> Outcome {
    if budget == 0 {
        return refused();
    }
    match tokio::task::spawn_blocking(move || build(&files, budget)).await {
        Ok(content) => Outcome::Text { content },
        Err(err) => Outcome::Failed { message: format!("the repo map could not be built: {err}") },
    }
}

fn refused() -> Outcome {
    Outcome::Failed { message: "a budget of 0 outlines nothing".into() }
}
