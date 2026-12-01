//! Detection of project checks for the verify loop (Stage 8 PR B).

use std::path::Path;

/// Detect checks from project files.
pub fn detect(root: &Path) -> Vec<String> {
    let mut checks = Vec::new();
    if root.join("Cargo.toml").is_file() {
        checks.push("cargo test".to_string());
        checks.push("cargo clippy --all-targets --all-features -- -D warnings".to_string());
    }
    if root.join("package.json").is_file() {
        checks.push("npm test".to_string());
        checks.push("npm run lint".to_string());
    }
    if root.join("pyproject.toml").is_file() {
        checks.push("pytest".to_string());
        checks.push("ruff check .".to_string());
    }
    checks
}
