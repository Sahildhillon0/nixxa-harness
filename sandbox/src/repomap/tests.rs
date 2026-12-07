//! The repo map, against files held in the test.

use std::collections::HashMap;

use async_trait::async_trait;
use nixxa_contracts::DirEntry;

use super::langs::Lang;
use super::{Tree, build, collect};

fn files(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items.iter().map(|(path, text)| (path.to_string(), text.to_string())).collect()
}

#[test]
fn every_language_has_a_tags_query_that_its_grammar_accepts() {
    for lang in Lang::ALL {
        assert!(lang.query().is_some(), "{lang:?}");
    }
}

#[test]
fn definitions_are_found_in_every_language() {
    let map = build(
        &files(&[
            ("a.rs", "pub struct RustThing;\nfn rust_fn() {}\n"),
            ("b.py", "class PyThing:\n    def py_method(self):\n        pass\n\ndef py_fn():\n    pass\n"),
            ("c.js", "function jsFn() {}\nclass JsThing {}\n"),
            ("d.ts", "interface TsThing { x: number }\nfunction tsFn(): void {}\n"),
            ("e.tsx", "function TsxThing() { return <div/>; }\n"),
            ("f.go", "package f\n\nfunc GoFn() {}\n\ntype GoThing struct{}\n"),
        ]),
        1_000,
    );
    for name in [
        "RustThing",
        "rust_fn",
        "PyThing",
        "py_fn",
        "jsFn",
        "JsThing",
        "TsThing",
        "tsFn",
        "TsxThing",
        "GoFn",
        "GoThing",
    ] {
        assert!(map.contains(name), "{name} is missing from:\n{map}");
    }
}

#[test]
fn the_file_other_files_refer_to_comes_first() {
    let map = build(
        &files(&[
            ("z_solo.rs", "pub fn solo() {}\n"),
            ("a_core.rs", "pub fn popular() {}\npub fn lonely() {}\n"),
            ("b_user.rs", "pub fn user_b() { popular(); }\n"),
            ("c_user.rs", "pub fn user_c() { popular(); }\n"),
        ]),
        1_000,
    );
    let at = |path: &str| map.find(path).unwrap_or_else(|| panic!("{path} is missing from:\n{map}"));
    assert!(at("a_core.rs") < at("b_user.rs"), "{map}");
    assert!(at("a_core.rs") < at("z_solo.rs"), "{map}");
}

#[test]
fn what_a_file_refers_to_in_itself_does_not_rank_it() {
    let map = build(
        &files(&[
            ("a_selfish.rs", "pub fn loop_a() { loop_a(); loop_a(); }\n"),
            ("b_plain.rs", "pub fn used() {}\n"),
            ("c_user.rs", "pub fn caller() { used(); }\n"),
        ]),
        1_000,
    );
    assert!(map.find("b_plain.rs") < map.find("a_selfish.rs"), "{map}");
}

#[test]
fn the_map_stays_within_its_budget_and_is_cut_between_lines() {
    let many: Vec<(String, String)> = (0..40)
        .map(|n| (format!("src/file{n}.rs"), format!("pub fn first_{n}() {{}}\npub fn second_{n}() {{}}\n")))
        .collect();
    for budget in 1..=120 {
        let map = build(&many, budget);
        assert!(map.len() <= budget as usize * 4, "{} bytes for {budget} tokens", map.len());
        assert!(map.is_empty() || map.ends_with('\n'), "cut inside a line: {map:?}");
    }
    assert!(build(&many, 1_000).contains("src/file39.rs"), "a large budget outlines every file");
}

#[test]
fn the_same_files_give_the_same_map_in_any_order() {
    let mut items = files(&[
        ("a.rs", "pub fn a() { b(); }\n"),
        ("b.rs", "pub fn b() { c(); }\n"),
        ("c.rs", "pub fn c() { a(); }\n"),
        ("d.py", "def d():\n    a()\n"),
    ]);
    let first = build(&items, 500);
    items.reverse();
    assert_eq!(first, build(&items, 500));
}

#[test]
fn text_that_is_not_source_gives_what_it_can_and_never_panics() {
    let map = build(&files(&[("broken.rs", "fn (((( {{{ struct\n"), ("ok.rs", "pub fn fine() {}\n")]), 500);
    assert!(map.contains("fine"), "{map}");
}

struct MemTree(HashMap<String, Option<String>>);

impl MemTree {
    fn of(items: &[(&str, &str)]) -> Self {
        Self(items.iter().map(|(path, text)| (path.to_string(), Some(text.to_string()))).collect())
    }
}

#[async_trait]
impl Tree for MemTree {
    async fn list(&self, dir: &str) -> Option<Vec<DirEntry>> {
        let prefix = if dir.is_empty() { String::new() } else { format!("{dir}/") };
        let mut entries: HashMap<String, bool> = HashMap::new();
        for path in self.0.keys().filter(|path| path.starts_with(&prefix)) {
            let rest = &path[prefix.len()..];
            match rest.split_once('/') {
                Some((name, _)) => entries.insert(name.to_string(), true),
                None => entries.insert(rest.to_string(), false),
            };
        }
        Some(entries.into_iter().map(|(name, is_dir)| DirEntry { name, is_dir, size: None }).collect())
    }

    async fn read(&self, path: &str) -> Option<String> {
        self.0.get(path).cloned().flatten()
    }
}

#[tokio::test]
async fn the_walk_reads_only_source_the_caller_allows() {
    let tree = MemTree::of(&[
        ("src/lib.rs", "pub fn lib() {}\n"),
        ("src/nested/deep.py", "def deep():\n    pass\n"),
        ("secrets/key.rs", "pub fn key() {}\n"),
        (".hidden/x.rs", "pub fn x() {}\n"),
        ("node_modules/pkg/index.js", "function p() {}\n"),
        ("target/debug/build.rs", "fn b() {}\n"),
        ("README.md", "# not source\n"),
        ("src/.private.rs", "pub fn private() {}\n"),
    ]);
    let mut paths: Vec<String> =
        collect(&tree, &["secrets/**".to_string()]).await.into_iter().map(|(path, _)| path).collect();
    paths.sort();
    assert_eq!(paths, ["src/lib.rs", "src/nested/deep.py"]);
}

#[tokio::test]
async fn the_walk_keeps_going_past_a_file_it_cannot_read() {
    let mut tree = MemTree::of(&[("a.rs", "pub fn a() {}\n"), ("c.rs", "pub fn c() {}\n")]);
    tree.0.insert("b.rs".into(), None);
    let paths: Vec<String> = collect(&tree, &[]).await.into_iter().map(|(path, _)| path).collect();
    assert_eq!(paths, ["a.rs", "c.rs"]);
}
