//! Ranking the files of a workspace and cutting the outline to a budget.

use std::collections::{HashMap, HashSet};

use tree_sitter::{Parser, Query};

use super::langs::Lang;
use super::outline::{Def, outline};

/// How many bytes a token is taken to be.
const BYTES_PER_TOKEN: usize = 4;
/// The most definitions one file shows, however many it has.
const MAX_SYMBOLS_PER_FILE: usize = 24;

struct Ranked<'a> {
    path: &'a str,
    score: usize,
    /// The file's most referred-to definitions, in the order they appear in the file.
    symbols: Vec<Def>,
}

/// The outline of `files` (workspace-relative path and text): the files other files refer to
/// most first, each with the definitions that are referred to most, as many as fit in `budget`
/// tokens, cut between lines. The same files give the same outline in any order.
pub(crate) fn build(files: &[(String, String)], budget: u32) -> String {
    let mut parser = Parser::new();
    let mut queries: HashMap<Lang, Option<Query>> = HashMap::new();
    let mut outlined = Vec::new();
    for (path, text) in files {
        let Some(lang) = Lang::of_path(path) else { continue };
        let Some(query) = queries.entry(lang).or_insert_with(|| lang.query()).as_ref() else { continue };
        if let Some(outline) = outline(&mut parser, lang, query, text) {
            outlined.push((path.as_str(), outline));
        }
    }

    let mut referrers: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (path, outline) in &outlined {
        for name in &outline.refs {
            referrers.entry(name).or_default().insert(path);
        }
    }

    let mut ranked: Vec<Ranked> = outlined
        .iter()
        .filter(|(_, outline)| !outline.defs.is_empty())
        .map(|(path, outline)| {
            let referred = |def: &Def| {
                referrers.get(def.name.as_str()).map_or(0, |files| files.iter().filter(|f| *f != path).count())
            };
            let mut seen = HashSet::new();
            let mut defs: Vec<(usize, &Def)> = outline
                .defs
                .iter()
                .filter(|def| seen.insert(def.name.as_str()))
                .map(|def| (referred(def), def))
                .collect();
            defs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.line.cmp(&b.1.line)));
            defs.truncate(MAX_SYMBOLS_PER_FILE);
            let score = defs.iter().map(|(score, _)| score).sum();
            let mut symbols: Vec<Def> = defs
                .into_iter()
                .map(|(_, def)| Def { name: def.name.clone(), kind: def.kind.clone(), line: def.line })
                .collect();
            symbols.sort_by_key(|def| def.line);
            Ranked { path, score, symbols }
        })
        .collect();
    ranked.sort_by(|a, b| b.score.cmp(&a.score).then(a.path.cmp(b.path)));

    let cap = budget as usize * BYTES_PER_TOKEN;
    let mut text = String::new();
    let mut shown = 0;
    'files: for file in &ranked {
        let header = format!("{}:\n", file.path);
        let mut lines = file.symbols.iter().map(|def| format!("  {}: {} {}\n", def.line, def.kind, def.name));
        let Some(first) = lines.next() else { continue };
        if text.len() + header.len() + first.len() > cap {
            break;
        }
        text.push_str(&header);
        text.push_str(&first);
        shown += 1;
        for line in lines {
            if text.len() + line.len() > cap {
                break 'files;
            }
            text.push_str(&line);
        }
    }
    let omitted = ranked.len() - shown;
    if omitted > 0 {
        let note = format!("({omitted} more files)\n");
        if text.len() + note.len() <= cap {
            text.push_str(&note);
        }
    }
    text
}
