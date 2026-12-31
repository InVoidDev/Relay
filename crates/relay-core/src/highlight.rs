//! Background syntax highlighting.
//!
//! Tokens carry a small theme-independent style index, so switching themes
//! does not require parsing again.

use ropey::Rope;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, mpsc};
use syntect::highlighting::{Color, HighlightState, Highlighter, RangedHighlightIterator, ScopeSelectors, StyleModifier, Theme, ThemeItem};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

pub static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Style names, in the order used by [`Span::style`].
pub const STYLES: &[(&str, &str)] = &[
    ("text", ""),
    ("comment", "comment, punctuation.definition.comment"),
    ("string", "string, punctuation.definition.string, markup.raw, markup.inline.raw"),
    ("escape", "constant.character.escape, string.regexp, constant.other.placeholder"),
    ("number", "constant.numeric"),
    ("constant", "constant.language, constant.character, constant.other, support.constant, variable.language"),
    ("keyword", "keyword, storage.modifier, keyword.control"),
    ("operator", "keyword.operator"),
    ("type", "storage.type, entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, entity.name.trait, entity.other.inherited-class, support.type, support.class, entity.name.namespace"),
    ("function", "entity.name.function, support.function, variable.function, entity.name.macro, support.macro"),
    ("parameter", "variable.parameter"),
    ("tag", "entity.name.tag, keyword.control.at-rule"),
    ("attribute", "entity.other.attribute-name, support.type.property-name, meta.mapping.key string, entity.name.tag.yaml, variable.annotation, meta.annotation"),
    ("heading", "markup.heading, entity.name.section, punctuation.definition.heading"),
    ("emphasis", "markup.bold, markup.italic"),
    ("link", "markup.underline.link, constant.other.reference.link"),
    ("inserted", "markup.inserted"),
    ("deleted", "markup.deleted"),
    ("changed", "markup.changed, meta.diff.range"),
    ("punctuation", "punctuation"),
    ("invalid", "invalid"),
];

static INDEX_THEME: LazyLock<Theme> = LazyLock::new(|| {
    let mut t = Theme::default();
    let color = |i: usize| Some(Color { r: i as u8, g: 0, b: 0, a: 255 });
    t.settings.foreground = color(0);
    t.scopes = STYLES
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, (_, sel))| ThemeItem {
            scope: ScopeSelectors::from_str(sel).expect("valid selector"),
            style: StyleModifier { foreground: color(i), background: None, font_style: None },
        })
        .collect();
    t
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    /// Length in bytes.
    pub len: u32,
    pub style: u8,
}

pub type LineSpans = Arc<[Span]>;

pub fn plain() -> &'static SyntaxReference {
    SYNTAXES.find_syntax_plain_text()
}

/// Picks a syntax from the file name, falling back to the first line.
pub fn detect(name: &str, first_line: &str) -> &'static SyntaxReference {
    let lower = name.to_lowercase();
    let known = match lower.as_str() {
        "cargo.lock" | "poetry.lock" | "uv.lock" => Some("TOML"),
        ".env" | ".bashrc" | ".zshrc" | ".profile" | "pkgbuild" => Some("Bourne Again Shell (bash)"),
        n if n.starts_with("dockerfile") || n.ends_with(".dockerfile") => Some("Dockerfile"),
        n if n.ends_with(".service") || n.ends_with(".timer") || n.ends_with(".conf") => Some("INI"),
        n if n.ends_with(".jsonc") => Some("JSON"),
        _ => None,
    };
    known
        .and_then(|n| SYNTAXES.find_syntax_by_name(n))
        .or_else(|| SYNTAXES.find_syntax_by_extension(name))
        .or_else(|| SYNTAXES.find_syntax_by_extension(&lower))
        .or_else(|| SYNTAXES.find_syntax_by_extension(crate::path::extension(&lower)))
        .or_else(|| SYNTAXES.find_syntax_by_first_line(first_line))
        .unwrap_or_else(plain)
}

pub fn syntax_names() -> Vec<&'static str> {
    let mut v: Vec<&str> = SYNTAXES.syntaxes().iter().filter(|s| !s.hidden).map(|s| s.name.as_str()).collect();
    v.sort_by_key(|s| s.to_lowercase());
    v.dedup();
    v
}

pub fn line_comment(syntax: &str) -> Option<&'static str> {
    Some(match syntax {
        "Python" | "Ruby" | "YAML" | "TOML" | "Dockerfile" | "Makefile" | "Perl" | "R" | "Elixir" | "Nix" | "CMake"
        | "INI" | "nginx" | "Fish" | "PowerShell" | "Terraform" | "HTTP Request and Response" => "#",
        s if s.contains("Shell") || s.contains("bash") || s.contains("Requirements") || s.contains("Apache") => "#",
        "Lua" | "SQL" | "Haskell" | "Elm" | "AppleScript" | "Ada" => "--",
        "LaTeX" | "TeX" | "Erlang" | "MATLAB" | "BibTeX" => "%",
        "Lisp" | "Clojure" | "Assembly (x86_64)" => ";",
        "VimL" => "\"",
        "Plain Text" | "Markdown" | "HTML" | "XML" | "CSS" | "JSON" => return None,
        _ => "//",
    })
}

pub struct Request {
    pub doc: u64,
    pub version: u64,
    pub text: Rope,
    pub syntax: String,
    /// First line whose highlighting may be stale.
    pub from: usize,
    /// Lines the user is looking at; delivered first.
    pub until: usize,
}

pub enum Msg {
    Highlight(Request),
    Forget(u64),
}

/// Highlighted lines starting at `start`.
pub struct Response {
    pub doc: u64,
    pub version: u64,
    pub start: usize,
    pub lines: Vec<LineSpans>,
}

type State = (ParseState, HighlightState);

struct DocState {
    syntax: String,
    /// State at the start of line `i * STRIDE`.
    checkpoints: Vec<State>,
}

const STRIDE: usize = 32;
const BATCH: usize = 512;
/// Beyond these sizes text stays plain, to keep editing instantaneous.
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINE: usize = 4000;

/// Starts the worker. `deliver` is called from its thread.
pub fn start(deliver: impl Fn(Response) + Send + 'static) -> mpsc::Sender<Msg> {
    let (tx, rx) = mpsc::channel::<Msg>();
    std::thread::Builder::new()
        .name("highlight".into())
        .spawn(move || {
            let mut docs: HashMap<u64, DocState> = HashMap::new();
            let mut queue: Vec<Request> = Vec::new();
            loop {
                if queue.is_empty() {
                    match rx.recv() {
                        Ok(m) => accept(m, &mut queue, &mut docs),
                        Err(_) => return,
                    }
                }
                while let Ok(m) = rx.try_recv() {
                    accept(m, &mut queue, &mut docs);
                }
                // Most recent request first: that is the focused document.
                if let Some(mut r) = queue.pop()
                    && let Some(next) = step(&mut r, &mut docs, &deliver) {
                        r.from = next;
                        queue.push(r);
                    }
            }
        })
        .expect("spawn highlighter");
    tx
}

fn accept(m: Msg, queue: &mut Vec<Request>, docs: &mut HashMap<u64, DocState>) {
    match m {
        Msg::Highlight(mut r) => {
            if let Some(i) = queue.iter().position(|q| q.doc == r.doc) {
                r.from = r.from.min(queue.remove(i).from);
            }
            queue.push(r);
        }
        Msg::Forget(d) => {
            queue.retain(|q| q.doc != d);
            docs.remove(&d);
        }
    }
}

/// Highlights one batch and returns the line to continue from.
fn step(r: &mut Request, docs: &mut HashMap<u64, DocState>, deliver: &impl Fn(Response)) -> Option<usize> {
    let total = r.text.len_lines();
    if r.text.len_bytes() > MAX_BYTES || r.syntax == "Plain Text" || r.from >= total {
        return None;
    }
    let syntax = SYNTAXES.find_syntax_by_name(&r.syntax)?;
    let hl = Highlighter::new(&INDEX_THEME);
    let doc = docs.entry(r.doc).or_insert_with(|| DocState { syntax: String::new(), checkpoints: Vec::new() });
    if doc.syntax != r.syntax || doc.checkpoints.is_empty() {
        doc.syntax = r.syntax.clone();
        doc.checkpoints = vec![(ParseState::new(syntax), HighlightState::new(&hl, ScopeStack::new()))];
        r.from = 0;
    }
    doc.checkpoints.truncate(r.from / STRIDE + 1);
    let start = (doc.checkpoints.len() - 1) * STRIDE;
    let (mut parse, mut state) = doc.checkpoints.last().unwrap().clone();
    let end = (start + BATCH).min(total);
    let mut lines = Vec::with_capacity(end - start);
    let mut text = String::new();
    for l in start..end {
        if l % STRIDE == 0 && l / STRIDE == doc.checkpoints.len() {
            doc.checkpoints.push((parse.clone(), state.clone()));
        }
        text.clear();
        text.extend(r.text.line(l).chunks());
        if text.len() > MAX_LINE {
            lines.push(Arc::from([]));
            continue;
        }
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let ops = parse.parse_line(&text, &SYNTAXES).unwrap_or_default();
        let mut spans: Vec<Span> = Vec::new();
        for (style, _, range) in RangedHighlightIterator::new(&mut state, &ops, &text, &hl) {
            let (len, style) = (range.len() as u32, style.foreground.r);
            match spans.last_mut() {
                Some(s) if s.style == style => s.len += len,
                _ => spans.push(Span { len, style }),
            }
        }
        lines.push(spans.into());
    }
    if end < total && end.is_multiple_of(STRIDE) && end / STRIDE == doc.checkpoints.len() {
        doc.checkpoints.push((parse, state));
    }
    deliver(Response { doc: r.doc, version: r.version, start, lines });
    (end < total).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_files() {
        for (n, want) in [("main.rs", "Rust"), ("a.py", "Python"), ("compose.yml", "YAML"), ("Dockerfile", "Dockerfile"),
            ("Cargo.toml", "TOML"), ("x.ts", "TypeScript"), ("Makefile", "Makefile"), ("a.json", "JSON"), ("README.md", "Markdown"),
            ("i.html", "HTML"), ("s.css", "CSS"), ("go.go", "Go"), ("a.c", "C"), ("a.txt", "Plain Text")] {
            assert_eq!(detect(n, "").name, want, "{n}");
        }
        assert_eq!(detect("tool", "#!/usr/bin/env python3\n").name, "Python");
    }

    #[test]
    fn incremental_equals_full() {
        let (tx, rx) = mpsc::channel();
        let h = start(move |r| drop(tx.send(r)));
        let mut src: Vec<String> = (0..1500).map(|i| format!("let x{i} = \"s\"; // c\n")).collect();
        let run = |doc, version, src: &[String], from| {
            let text = Rope::from_str(&src.concat());
            let n = text.len_lines();
            h.send(Msg::Highlight(Request { doc, version, text, syntax: "Rust".into(), from, until: 0 })).unwrap();
            let mut out: Vec<LineSpans> = vec![Arc::from([]); n];
            loop {
                let r = rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
                let end = r.start + r.lines.len();
                out[r.start..end].clone_from_slice(&r.lines);
                if end == n { return out; }
            }
        };
        let first = run(1, 0, &src, 0);
        assert!(first[0].len() > 4);
        src[700] = "/* open\n".into();
        let inc = run(1, 1, &src, 700);
        let full = run(2, 0, &src, 0);
        assert_eq!(inc[700..], full[700..]);
        assert_eq!(full[1400].len(), 1, "inside a block comment");
    }
}
