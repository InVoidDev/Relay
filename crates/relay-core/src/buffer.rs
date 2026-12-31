//! A text buffer with multiple selections and transactional undo.
//! All positions are character indices.

pub use ropey::Rope;
use ropey::RopeSlice;
use std::ops::Range;
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sel {
    pub anchor: usize,
    pub head: usize,
    /// Visual column that vertical movement tries to return to.
    pub goal: Option<usize>,
}

impl Sel {
    pub fn caret(p: usize) -> Self {
        Self { anchor: p, head: p, goal: None }
    }
    pub fn new(anchor: usize, head: usize) -> Self {
        Self { anchor, head, goal: None }
    }
    pub fn start(&self) -> usize {
        self.anchor.min(self.head)
    }
    pub fn end(&self) -> usize {
        self.anchor.max(self.head)
    }
    pub fn range(&self) -> Range<usize> {
        self.start()..self.end()
    }
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// Replace `range` with `text`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub range: Range<usize>,
    pub text: String,
}

/// What changed, for consumers that track lines or offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub range: Range<usize>,
    pub inserted: usize,
    pub line: usize,
    pub old_lines: usize,
    pub new_lines: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    /// Never merges with neighbouring transactions.
    Single,
    Typing,
    Deleting,
}

struct Tx {
    /// Edits that undo the transaction, in application order.
    inverse: Vec<Edit>,
    before: Vec<Sel>,
    after: Vec<Sel>,
    group: Group,
    /// Revision identities on either side, so that undoing back to the saved
    /// state clears the modified flag.
    rev_before: u64,
    rev_after: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Indent {
    pub width: usize,
    pub tabs: bool,
}

impl Indent {
    pub fn unit(&self) -> String {
        if self.tabs { "\t".into() } else { " ".repeat(self.width) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Left, Right, Up, Down, WordLeft, WordRight, LineStart, LineEnd, DocStart, DocEnd,
    /// Signed number of lines.
    Lines(isize),
}

pub struct Buffer {
    rope: Rope,
    sels: Vec<Sel>,
    undo: Vec<Tx>,
    redo: Vec<Tx>,
    rev: u64,
    next_rev: u64,
    saved_rev: Option<u64>,
    /// Increases on every content change, including undo.
    pub version: u64,
    changes: Vec<Change>,
    pub indent: Indent,
    /// Whether `indent` follows from the text, rather than being a guess.
    pub indent_found: bool,
    /// Prevents the next edit from merging into the previous undo step.
    seal: bool,
}

const UNDO_LIMIT: usize = 5000;

impl Buffer {
    pub fn new(text: &str) -> Self {
        let found = detect_indent(text);
        Self {
            rope: Rope::from_str(text),
            sels: vec![Sel::caret(0)],
            undo: Vec::new(),
            redo: Vec::new(),
            rev: 0,
            next_rev: 1,
            saved_rev: Some(0),
            version: 0,
            changes: Vec::new(),
            indent_found: found.is_some(),
            indent: found.unwrap_or(Indent { width: 4, tabs: false }),
            seal: false,
        }
    }

    pub fn rope(&self) -> &Rope { &self.rope }
    pub fn text(&self) -> String { self.rope.to_string() }
    pub fn len(&self) -> usize { self.rope.len_chars() }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn lines(&self) -> usize { self.rope.len_lines() }
    pub fn sels(&self) -> &[Sel] { &self.sels }
    pub fn main(&self) -> Sel { *self.sels.last().unwrap() }
    pub fn revision(&self) -> u64 { self.rev }
    pub fn modified(&self) -> bool { self.saved_rev != Some(self.rev) }
    /// Marks the content as it was at `rev` as being what is on disk.
    pub fn mark_saved(&mut self, rev: u64) { self.saved_rev = Some(rev); self.seal = true; }
    /// Marks the content as differing from disk even if nothing was typed.
    pub fn mark_unsaved(&mut self) { self.saved_rev = None; }
    pub fn take_changes(&mut self) -> Vec<Change> { std::mem::take(&mut self.changes) }
    pub fn pending_changes(&self) -> usize { self.changes.len() }
    pub fn can_undo(&self) -> bool { !self.undo.is_empty() }
    pub fn can_redo(&self) -> bool { !self.redo.is_empty() }

    pub fn slice(&self, r: Range<usize>) -> String {
        self.rope.slice(r.start.min(self.len())..r.end.min(self.len())).to_string()
    }
    pub fn line_of(&self, p: usize) -> usize { self.rope.char_to_line(p.min(self.len())) }
    pub fn line_start(&self, l: usize) -> usize { self.rope.line_to_char(l.min(self.lines())) }
    /// End of a line, before its terminator.
    pub fn line_end(&self, l: usize) -> usize {
        let e = self.line_start(l + 1);
        if e > self.line_start(l) && self.rope.char(e - 1) == '\n' { e - 1 } else { e }
    }
    pub fn line_text(&self, l: usize) -> String { self.slice(self.line_start(l)..self.line_end(l)) }
    pub fn line_slice(&self, l: usize) -> RopeSlice<'_> { self.rope.slice(self.line_start(l)..self.line_end(l)) }
    pub fn char_at(&self, p: usize) -> Option<char> { self.rope.get_char(p) }

    pub fn set_sels(&mut self, v: Vec<Sel>) {
        if !v.is_empty() {
            self.sels = v;
            self.normalize();
            self.seal = true;
        }
    }

    /// Clamps, sorts and merges selections. The main one stays last if it can.
    fn normalize(&mut self) {
        let n = self.len();
        for s in &mut self.sels {
            s.anchor = s.anchor.min(n);
            s.head = s.head.min(n);
        }
        if self.sels.len() < 2 {
            return;
        }
        let main = *self.sels.last().unwrap();
        self.sels.sort_by_key(|s| (s.start(), s.end()));
        let mut out: Vec<Sel> = Vec::with_capacity(self.sels.len());
        for s in self.sels.drain(..) {
            match out.last_mut() {
                Some(l) if s.start() < l.end() || (s.start() == l.end() && (s.is_empty() || l.is_empty())) => {
                    let (a, b) = (l.start(), l.end().max(s.end()));
                    let forward = if l.is_empty() { s.head >= s.anchor } else { l.head >= l.anchor };
                    *l = if forward { Sel::new(a, b) } else { Sel::new(b, a) };
                }
                _ => out.push(s),
            }
        }
        if let Some(i) = out.iter().position(|s| s.start() <= main.head && main.head <= s.end()) {
            let m = out.remove(i);
            out.push(m);
        }
        self.sels = out;
    }

    /// Applies non-overlapping edits as one undo step. `after` receives the
    /// edited ranges' new positions, in document order, to place selections.
    pub fn apply(&mut self, mut edits: Vec<Edit>, group: Group, after: impl FnOnce(&[Range<usize>]) -> Vec<Sel>) {
        edits.retain(|e| !(e.range.is_empty() && e.text.is_empty()));
        edits.sort_by_key(|e| (e.range.start, e.range.end));
        debug_assert!(edits.windows(2).all(|w| w[0].range.end <= w[1].range.start));
        let before = self.sels.clone();
        if edits.is_empty() {
            let v = after(&[]);
            if !v.is_empty() {
                self.sels = v;
                self.normalize();
            }
            return;
        }
        let mut ranges = Vec::with_capacity(edits.len());
        let mut inverse = Vec::with_capacity(edits.len());
        let mut shift = 0isize;
        for e in &edits {
            let at = e.range.start.wrapping_add_signed(shift);
            let n = e.text.chars().count();
            let old = self.replace(at..at + e.range.len(), &e.text);
            inverse.push(Edit { range: at..at + n, text: old });
            ranges.push(at..at + n);
            shift += n as isize - e.range.len() as isize;
        }
        inverse.reverse();
        let sels = after(&ranges);
        if !sels.is_empty() {
            self.sels = sels;
        }
        self.normalize();
        let rev_before = self.rev;
        self.rev = self.next_rev;
        self.next_rev += 1;
        self.redo.clear();
        let merge = !self.seal
            && group != Group::Single
            && self.undo.last().is_some_and(|t| t.group == group && t.after == before && Some(t.rev_after) != self.saved_rev);
        self.seal = false;
        if merge {
            let t = self.undo.last_mut().unwrap();
            inverse.append(&mut t.inverse);
            t.inverse = inverse;
            t.after = self.sels.clone();
            t.rev_after = self.rev;
        } else {
            self.undo.push(Tx { inverse, before, after: self.sels.clone(), group, rev_before, rev_after: self.rev });
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
        }
    }

    fn replace(&mut self, r: Range<usize>, text: &str) -> String {
        let old = self.slice(r.clone());
        let line = self.line_of(r.start);
        let old_lines = old.matches('\n').count() + 1;
        self.rope.remove(r.clone());
        self.rope.insert(r.start, text);
        let inserted = text.chars().count();
        // Recomputed from the rope: joining \r and \n can alter line counts.
        let new_lines = self.line_of(r.start + inserted) - line + 1;
        self.changes.push(Change { range: r, inserted, line, old_lines, new_lines });
        self.version += 1;
        old
    }

    fn revert(&mut self, tx: Tx, back: bool) -> Tx {
        let mut inverse = Vec::with_capacity(tx.inverse.len());
        for e in &tx.inverse {
            let old = self.replace(e.range.clone(), &e.text);
            inverse.push(Edit { range: e.range.start..e.range.start + e.text.chars().count(), text: old });
        }
        inverse.reverse();
        self.sels = if back { tx.before.clone() } else { tx.after.clone() };
        self.normalize();
        self.rev = if back { tx.rev_before } else { tx.rev_after };
        self.seal = true;
        Tx { inverse, ..tx }
    }

    pub fn undo(&mut self) -> bool {
        let Some(t) = self.undo.pop() else { return false };
        let t = self.revert(t, true);
        self.redo.push(t);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(t) = self.redo.pop() else { return false };
        let t = self.revert(t, false);
        self.undo.push(t);
        true
    }

    /// Replaces the whole text through a minimal line diff, so that cursors,
    /// folds and undo history survive a reload.
    pub fn set_text(&mut self, new: &str) {
        let old = self.text();
        if old == new {
            return;
        }
        let (a, b) = (crate::merge::lines(&old), crate::merge::lines(new));
        let chars = |v: &[&str]| v.iter().map(|s| s.chars().count()).sum::<usize>();
        let mut edits = Vec::new();
        let (mut line, mut at) = (0, 0);
        for h in crate::merge::diff(&a, &b) {
            at += chars(&a[line..h.base.start]);
            let n = chars(&a[h.base.clone()]);
            edits.push(Edit { range: at..at + n, text: b[h.new.clone()].concat() });
            at += n;
            line = h.base.end;
        }
        let sels: Vec<Sel> = self.sels.iter().map(|s| Sel::new(shift_pos(s.anchor, &edits), shift_pos(s.head, &edits))).collect();
        self.apply(edits, Group::Single, |_| sels);
    }

    // ---- movement -------------------------------------------------------

    pub fn next_grapheme(&self, p: usize) -> usize { self.grapheme(p, true) }
    pub fn prev_grapheme(&self, p: usize) -> usize { self.grapheme(p, false) }

    fn grapheme(&self, p: usize, forward: bool) -> usize {
        let byte = self.rope.char_to_byte(p.min(self.len()));
        let total = self.rope.len_bytes();
        let mut cur = GraphemeCursor::new(byte, total, true);
        let (mut chunk, mut start) = {
            let (c, b, _, _) = self.rope.chunk_at_byte(if forward || byte == 0 { byte } else { byte - 1 });
            (c, b)
        };
        loop {
            let r = if forward { cur.next_boundary(chunk, start) } else { cur.prev_boundary(chunk, start) };
            match r {
                Ok(b) => return self.rope.byte_to_char(b.unwrap_or(if forward { total } else { 0 })),
                Err(GraphemeIncomplete::NextChunk) => (chunk, start) = {
                    let (c, b, _, _) = self.rope.chunk_at_byte(start + chunk.len());
                    (c, b)
                },
                Err(GraphemeIncomplete::PrevChunk) => (chunk, start) = {
                    let (c, b, _, _) = self.rope.chunk_at_byte(start - 1);
                    (c, b)
                },
                Err(GraphemeIncomplete::PreContext(n)) => {
                    let (c, b, _, _) = self.rope.chunk_at_byte(n - 1);
                    cur.provide_context(c, b);
                }
                Err(_) => return if forward { (p + 1).min(self.len()) } else { p.saturating_sub(1) },
            }
        }
    }

    fn word_right(&self, mut p: usize) -> usize {
        let n = self.len();
        if p < n && self.rope.char(p) == '\n' {
            return p + 1;
        }
        while p < n && matches!(class(self.rope.char(p)), Class::Space) && self.rope.char(p) != '\n' { p += 1; }
        if p < n && self.rope.char(p) != '\n' {
            let c = class(self.rope.char(p));
            while p < n && class(self.rope.char(p)) == c { p += 1; }
        }
        p
    }

    fn word_left(&self, mut p: usize) -> usize {
        if p > 0 && self.rope.char(p - 1) == '\n' {
            return p - 1;
        }
        while p > 0 && class(self.rope.char(p - 1)) == Class::Space && self.rope.char(p - 1) != '\n' { p -= 1; }
        if p > 0 && self.rope.char(p - 1) != '\n' {
            let c = class(self.rope.char(p - 1));
            while p > 0 && class(self.rope.char(p - 1)) == c { p -= 1; }
        }
        p
    }

    pub fn word_at(&self, p: usize) -> Range<usize> {
        let word = |i: usize| self.rope.get_char(i).is_some_and(|c| class(c) == Class::Word);
        let (mut a, mut b) = (p, p);
        while a > 0 && word(a - 1) { a -= 1; }
        while word(b) { b += 1; }
        if a == b && p < self.line_end(self.line_of(p)) { p..self.next_grapheme(p) } else { a..b }
    }

    /// Visual column of a position, with tabs expanded.
    pub fn column(&self, p: usize) -> usize {
        let l = self.line_start(self.line_of(p));
        self.rope.slice(l..p).chars().fold(0, |c, ch| c + char_width(ch, c, self.indent.width))
    }

    pub fn pos_at_column(&self, line: usize, col: usize) -> usize {
        let line = line.min(self.lines() - 1);
        let mut c = 0;
        let start = self.line_start(line);
        for (i, ch) in self.line_slice(line).chars().enumerate() {
            let w = char_width(ch, c, self.indent.width);
            if c + w > col {
                return start + i + usize::from((col - c) * 2 > w);
            }
            c += w;
        }
        self.line_end(line)
    }

    pub fn move_sels(&mut self, m: Motion, extend: bool, next_line: impl Fn(usize, isize) -> usize) {
        let v = self
            .sels
            .iter()
            .map(|s| {
                let h = s.head;
                let mut goal = None;
                let to = match m {
                    Motion::Left if !extend && !s.is_empty() => s.start(),
                    Motion::Right if !extend && !s.is_empty() => s.end(),
                    Motion::Left => self.prev_grapheme(h),
                    Motion::Right => self.next_grapheme(h),
                    Motion::WordLeft => self.word_left(h),
                    Motion::WordRight => self.word_right(h),
                    Motion::LineStart => {
                        let l = self.line_start(self.line_of(h));
                        let t = l + self.leading_ws(self.line_of(h));
                        if h == t { l } else { t }
                    }
                    Motion::LineEnd => self.line_end(self.line_of(h)),
                    Motion::DocStart => 0,
                    Motion::DocEnd => self.len(),
                    Motion::Up | Motion::Down | Motion::Lines(_) => {
                        let d = match m { Motion::Up => -1, Motion::Down => 1, Motion::Lines(n) => n, _ => unreachable!() };
                        let col = s.goal.unwrap_or_else(|| self.column(h));
                        goal = Some(col);
                        let l = self.line_of(h);
                        let t = next_line(l, d);
                        if t == l { if d < 0 { 0 } else { self.len() } } else { self.pos_at_column(t, col) }
                    }
                };
                Sel { anchor: if extend { s.anchor } else { to }, head: to, goal }
            })
            .collect();
        self.set_sels(v);
    }

    pub fn leading_ws(&self, line: usize) -> usize {
        self.line_slice(line).chars().take_while(|c| *c == ' ' || *c == '\t').count()
    }

    // ---- editing --------------------------------------------------------

    /// Replaces every selection with `text` and leaves carets behind it.
    pub fn insert(&mut self, text: &str, group: Group) {
        let edits = self.sorted_sels().iter().map(|s| Edit { range: s.range(), text: text.into() }).collect();
        self.apply(edits, group, |r| r.iter().map(|r| Sel::caret(r.end)).collect());
    }

    /// Pastes, distributing lines over carets when the counts match.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let parts: Vec<&str> = text.lines().collect();
        if self.sels.len() > 1 && parts.len() == self.sels.len() {
            let edits = self.sorted_sels().iter().zip(parts).map(|(s, t)| Edit { range: s.range(), text: t.into() }).collect();
            self.apply(edits, Group::Single, |r| r.iter().map(|r| Sel::caret(r.end)).collect());
        } else {
            self.insert(&text, Group::Single);
        }
    }

    fn sorted_sels(&self) -> Vec<Sel> {
        let mut v = self.sels.clone();
        v.sort_by_key(|s| s.start());
        v
    }

    /// Types one character, handling bracket pairs. `pair` disables them.
    pub fn type_char(&mut self, c: char, pair: bool) {
        const PAIRS: &[(char, char)] = &[('(', ')'), ('[', ']'), ('{', '}'), ('"', '"'), ('\'', '\''), ('`', '`')];
        let sels = self.sorted_sels();
        if pair {
            if sels.iter().all(|s| s.is_empty() && self.char_at(s.head) == Some(c)) && PAIRS.iter().any(|p| p.1 == c) {
                self.set_sels(sels.iter().map(|s| Sel::caret(s.head + 1)).collect());
                self.seal = false;
                return;
            }
            if let Some((o, cl)) = PAIRS.iter().find(|p| p.0 == c) {
                if sels.iter().all(|s| !s.is_empty()) {
                    let edits = sels.iter().flat_map(|s| {
                        [Edit { range: s.start()..s.start(), text: o.to_string() }, Edit { range: s.end()..s.end(), text: cl.to_string() }]
                    }).collect();
                    self.apply(edits, Group::Single, |r| r.chunks(2).map(|p| Sel::new(p[0].end, p[1].start)).collect());
                    return;
                }
                let fits = |s: &Sel| {
                    let next = self.char_at(s.head);
                    let prev = s.head.checked_sub(1).and_then(|p| self.char_at(p));
                    next.is_none_or(|n| n.is_whitespace() || ")]},;:".contains(n))
                        && (o != cl || prev.is_none_or(|p| class(p) != Class::Word && p != c))
                };
                if sels.iter().all(|s| s.is_empty() && fits(s)) {
                    let edits = sels.iter().map(|s| Edit { range: s.range(), text: format!("{o}{cl}") }).collect();
                    self.apply(edits, Group::Typing, |r| r.iter().map(|r| Sel::caret(r.start + 1)).collect());
                    return;
                }
            }
            // A closing brace on a blank line lines up with its opener.
            if c == '}' && sels.len() == 1 && sels[0].is_empty() {
                let (h, l) = (sels[0].head, self.line_of(sels[0].head));
                let ls = self.line_start(l);
                if h > ls && self.slice(ls..h).trim().is_empty()
                    && let Some(open) = self.enclosing_open(h) {
                        let ol = self.line_of(open);
                        let ws: String = self.line_text(ol).chars().take(self.leading_ws(ol)).collect();
                        self.apply(vec![Edit { range: ls..h, text: format!("{ws}}}") }], Group::Single, |r| vec![Sel::caret(r[0].end)]);
                        return;
                    }
            }
        }
        self.insert(c.encode_utf8(&mut [0; 4]), Group::Typing);
    }

    pub fn newline(&mut self) {
        let unit = self.indent.unit();
        let mut carets = Vec::new();
        let edits = self.sorted_sels().iter().map(|s| {
            let l = self.line_of(s.start());
            let ls = self.line_start(l);
            let ws: String = self.line_text(l).chars().take(self.leading_ws(l).min(s.start() - ls)).collect();
            let before = self.slice(ls..s.start());
            let last = before.trim_end().chars().last();
            let next = self.char_at(s.end());
            let mut text = format!("\n{ws}");
            if matches!(last, Some('{' | '(' | '[' | ':')) {
                text.push_str(&unit);
                carets.push(text.chars().count());
                if matches!((last, next), (Some('{'), Some('}')) | (Some('('), Some(')')) | (Some('['), Some(']'))) {
                    text.push_str(&format!("\n{ws}"));
                }
            } else {
                carets.push(text.chars().count());
            }
            Edit { range: s.range(), text }
        }).collect();
        self.apply(edits, Group::Single, |r| r.iter().zip(carets).map(|(r, c)| Sel::caret(r.start + c)).collect());
    }

    pub fn delete(&mut self, m: Motion) {
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for s in self.sorted_sels() {
            let h = s.head;
            let r = if !s.is_empty() { s.range() } else {
                match m {
                    Motion::Left => {
                        let ls = self.line_start(self.line_of(h));
                        let before = self.slice(ls..h);
                        let w = self.indent.width;
                        if !self.indent.tabs && !before.is_empty() && before.chars().all(|c| c == ' ') {
                            let n = before.len();
                            h - if n.is_multiple_of(w) { w } else { n % w }..h
                        } else {
                            let p = self.prev_grapheme(h);
                            let pair = p < h && matches!((self.char_at(p), self.char_at(h)),
                                (Some('('), Some(')')) | (Some('['), Some(']')) | (Some('{'), Some('}'))
                                | (Some('"'), Some('"')) | (Some('\''), Some('\'')) | (Some('`'), Some('`')));
                            p..if pair { h + 1 } else { h }
                        }
                    }
                    Motion::Right => h..self.next_grapheme(h),
                    Motion::WordLeft => self.word_left(h)..h,
                    Motion::WordRight => h..self.word_right(h),
                    Motion::LineStart => self.line_start(self.line_of(h))..h,
                    Motion::LineEnd => h..self.line_end(self.line_of(h)).max((h + 1).min(self.len()).min(self.line_end(self.line_of(h)) + 1)),
                    _ => h..h,
                }
            };
            match ranges.last_mut() {
                Some(l) if r.start < l.end => l.end = l.end.max(r.end),
                _ => ranges.push(r),
            }
        }
        if ranges.iter().all(|r| r.is_empty()) {
            return;
        }
        let edits = ranges.into_iter().map(|range| Edit { range, text: String::new() }).collect();
        self.apply(edits, Group::Deleting, |r| r.iter().map(|r| Sel::caret(r.start)).collect());
    }

    /// Lines touched by selections, without duplicates.
    pub fn selected_lines(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.sels.iter().flat_map(|s| {
            let a = self.line_of(s.start());
            let b = self.line_of(s.end());
            a..=if b > a && s.end() == self.line_start(b) { b - 1 } else { b }
        }).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Applies edits and carries the selections along.
    pub fn edit_keeping_sels(&mut self, mut edits: Vec<Edit>) {
        edits.sort_by_key(|e| e.range.start);
        let v = self.sels.iter().map(|s| Sel::new(shift_pos(s.anchor, &edits), shift_pos(s.head, &edits))).collect();
        self.apply(edits, Group::Single, |_| v);
    }

    pub fn tab(&mut self) {
        let multi = self.sels.iter().any(|s| self.line_of(s.start()) != self.line_of(s.end()));
        if multi {
            return self.indent_lines();
        }
        let edits = self.sorted_sels().iter().map(|s| {
            let text = if self.indent.tabs { "\t".into() } else {
                " ".repeat(self.indent.width - self.column(s.start()) % self.indent.width)
            };
            Edit { range: s.range(), text }
        }).collect();
        self.apply(edits, Group::Typing, |r| r.iter().map(|r| Sel::caret(r.end)).collect());
    }

    pub fn indent_lines(&mut self) {
        let unit = self.indent.unit();
        let edits = self.selected_lines().into_iter().filter(|l| self.line_end(*l) > self.line_start(*l))
            .map(|l| Edit { range: self.line_start(l)..self.line_start(l), text: unit.clone() }).collect();
        self.edit_keeping_sels(edits);
    }

    pub fn unindent_lines(&mut self) {
        let w = self.indent.width;
        let edits = self.selected_lines().into_iter().map(|l| {
            let s = self.line_start(l);
            let t = self.line_text(l);
            let n = if t.starts_with('\t') { 1 } else { t.chars().take(w).take_while(|c| *c == ' ').count() };
            Edit { range: s..s + n, text: String::new() }
        }).collect();
        self.edit_keeping_sels(edits);
    }

    pub fn toggle_comment(&mut self, token: &str) {
        let lines: Vec<usize> = self.selected_lines().into_iter().filter(|l| !self.line_text(*l).trim().is_empty()).collect();
        if lines.is_empty() {
            return;
        }
        let n = token.chars().count();
        let all = lines.iter().all(|l| self.line_text(*l).trim_start().starts_with(token));
        let col = lines.iter().map(|l| self.leading_ws(*l)).min().unwrap_or(0);
        let edits = lines.iter().map(|&l| {
            let s = self.line_start(l);
            if all {
                let p = s + self.leading_ws(l);
                let sp = usize::from(self.char_at(p + n) == Some(' '));
                Edit { range: p..p + n + sp, text: String::new() }
            } else {
                Edit { range: s + col..s + col, text: format!("{token} ") }
            }
        }).collect();
        self.edit_keeping_sels(edits);
    }

    pub fn duplicate(&mut self) {
        let edits: Vec<Edit> = self.sorted_sels().iter().map(|s| {
            if s.is_empty() {
                let l = self.line_of(s.head);
                let p = self.line_start(l);
                Edit { range: p..p, text: format!("{}\n", self.line_text(l)) }
            } else {
                Edit { range: s.start()..s.start(), text: self.slice(s.range()) }
            }
        }).collect();
        // Two carets on one line duplicate it once.
        let mut edits = edits;
        edits.dedup_by_key(|e| e.range.start);
        self.edit_keeping_sels(edits);
    }

    /// Contiguous groups of selected lines.
    fn line_blocks(&self) -> Vec<Range<usize>> {
        let mut v: Vec<Range<usize>> = Vec::new();
        for l in self.selected_lines() {
            match v.last_mut() {
                Some(r) if r.end == l => r.end += 1,
                _ => v.push(l..l + 1),
            }
        }
        v
    }

    pub fn move_lines(&mut self, down: bool) {
        let blocks = self.line_blocks();
        if (down && blocks.last().is_none_or(|b| b.end >= self.lines())) || (!down && blocks.first().is_none_or(|b| b.start == 0)) {
            return;
        }
        let mut edits = Vec::new();
        let mut moves: Vec<(Range<usize>, isize)> = Vec::new();
        for b in &blocks {
            let other = if down { b.end } else { b.start - 1 };
            let block = self.line_start(b.start)..self.line_end(b.end - 1);
            let o = self.line_start(other)..self.line_end(other);
            let (bt, ot) = (self.slice(block.clone()), self.slice(o.clone()));
            let n = (o.len() + 1) as isize;
            moves.push((block.clone(), if down { n } else { -n }));
            edits.push(if down { Edit { range: block.start..o.end, text: format!("{ot}\n{bt}") } }
                       else { Edit { range: o.start..block.end, text: format!("{bt}\n{ot}") } });
        }
        let at = |p: usize| moves.iter().find(|(r, _)| r.start <= p && p <= r.end + 1).map_or(p, |(_, d)| p.wrapping_add_signed(*d));
        let v = self.sels.iter().map(|s| Sel::new(at(s.anchor), at(s.head))).collect();
        self.apply(edits, Group::Single, |_| v);
    }

    pub fn delete_lines(&mut self) {
        let edits = self.line_blocks().into_iter().map(|b| {
            let mut r = self.line_start(b.start)..self.line_start(b.end);
            if b.end == self.lines() && r.start > 0 { r.start -= 1; }
            Edit { range: r, text: String::new() }
        }).collect();
        self.edit_keeping_sels(edits);
    }

    pub fn join_lines(&mut self) {
        let mut edits: Vec<Edit> = self.line_blocks().iter().flat_map(|b| {
            let last = if b.len() > 1 { b.end - 1 } else { b.end };
            (b.start..last).filter(|l| l + 1 < self.lines()).map(|l| {
                let e = self.line_end(l);
                let n = self.line_start(l + 1) + self.leading_ws(l + 1);
                Edit { range: e..n, text: if n == self.line_end(l + 1) { String::new() } else { " ".into() } }
            }).collect::<Vec<_>>()
        }).collect();
        edits.dedup_by_key(|e| e.range.start);
        self.edit_keeping_sels(edits);
    }

    /// Rewrites each selection, keeping it selected.
    pub fn transform(&mut self, f: impl Fn(&str) -> String) {
        let edits: Vec<Edit> = self.sorted_sels().iter().map(|s| {
            let r = if s.is_empty() { self.word_at(s.head) } else { s.range() };
            Edit { text: f(&self.slice(r.clone())), range: r }
        }).collect();
        if edits.windows(2).any(|w| w[0].range.end > w[1].range.start) { return; }
        self.apply(edits, Group::Single, |r| r.iter().map(|r| Sel::new(r.start, r.end)).collect());
    }

    /// Selected text, or whole lines for empty selections as Sublime does.
    pub fn copy(&self) -> String {
        let sels = self.sorted_sels();
        if sels.iter().all(|s| s.is_empty()) {
            let mut l: Vec<usize> = sels.iter().map(|s| self.line_of(s.head)).collect();
            l.dedup();
            return l.iter().map(|l| self.line_text(*l) + "\n").collect();
        }
        sels.iter().filter(|s| !s.is_empty()).map(|s| self.slice(s.range())).collect::<Vec<_>>().join("\n")
    }

    // ---- selections -----------------------------------------------------

    /// Selects the word under each caret, or adds the next occurrence.
    pub fn select_next_occurrence(&mut self) {
        if self.sels.iter().any(|s| s.is_empty()) {
            let v = self.sels.iter().map(|s| if s.is_empty() { let r = self.word_at(s.head); Sel::new(r.start, r.end) } else { *s }).collect();
            return self.set_sels(v);
        }
        let main = self.main();
        let needle = self.slice(main.range());
        let text = self.text();
        let from = self.rope.char_to_byte(main.end());
        let taken = |r: &Range<usize>| self.sels.iter().any(|s| s.range() == *r);
        let found = text[from..].match_indices(&needle).map(|(i, _)| i + from).chain(text[..from].match_indices(&needle).map(|(i, _)| i))
            .map(|b| { let s = self.rope.byte_to_char(b); s..s + needle.chars().count() })
            .find(|r| !taken(r));
        if let Some(r) = found {
            let mut v = self.sels.clone();
            v.push(Sel::new(r.start, r.end));
            self.set_sels(v);
        }
    }

    pub fn select_all_occurrences(&mut self) {
        let m = self.main();
        let r = if m.is_empty() { self.word_at(m.head) } else { m.range() };
        let needle = self.slice(r);
        if needle.is_empty() { return; }
        let n = needle.chars().count();
        let v = self.text().match_indices(&needle).map(|(b, _)| { let s = self.rope.byte_to_char(b); Sel::new(s, s + n) }).collect();
        self.set_sels(v);
    }

    pub fn add_caret_vertically(&mut self, down: bool) {
        let sels = self.sorted_sels();
        let s = if down { *sels.last().unwrap() } else { sels[0] };
        let l = self.line_of(s.head);
        if (down && l + 1 >= self.lines()) || (!down && l == 0) { return; }
        let col = s.goal.unwrap_or_else(|| self.column(s.head));
        let p = self.pos_at_column(if down { l + 1 } else { l - 1 }, col);
        let mut v = self.sels.clone();
        v.push(Sel { goal: Some(col), ..Sel::caret(p) });
        self.set_sels(v);
    }

    pub fn split_into_lines(&mut self) {
        let v = self.sorted_sels().iter().flat_map(|s| {
            (self.line_of(s.start())..=self.line_of(s.end())).filter_map(|l| {
                let (a, b) = (s.start().max(self.line_start(l)), s.end().min(self.line_end(l)));
                (a <= b && !(a == b && !s.is_empty() && a == s.end())).then(|| Sel::new(a, b))
            }).collect::<Vec<_>>()
        }).collect();
        self.set_sels(v);
    }

    pub fn select_lines(&mut self) {
        let v = self.sels.iter().map(|s| {
            Sel::new(self.line_start(self.line_of(s.start())), self.line_start(self.line_of(s.end()) + 1).min(self.len()))
        }).collect();
        self.set_sels(v);
    }

    pub fn select_brackets(&mut self) {
        let v = self.sels.iter().map(|s| {
            // Grow outwards when the current bracket body is already selected.
            let from = if s.is_empty() { s.head } else { s.start().saturating_sub(1) };
            match self.enclosing_open(from).and_then(|o| self.matching(o).map(|c| (o, c))) {
                Some((o, c)) => Sel::new(o + 1, c),
                None => *s,
            }
        }).collect();
        self.set_sels(v);
    }

    // ---- brackets -------------------------------------------------------

    const SCAN: usize = 100_000;

    /// The bracket matching the one at `p`.
    pub fn matching(&self, p: usize) -> Option<usize> {
        let c = self.char_at(p)?;
        let (o, forward) = match c { '(' => (')', true), '[' => (']', true), '{' => ('}', true),
            ')' => ('(', false), ']' => ('[', false), '}' => ('{', false), _ => return None };
        let mut depth = 0;
        let mut step = |i: usize, x: char| {
            if x == c { depth += 1 } else if x == o { depth -= 1; if depth == 0 { return Some(i); } }
            None
        };
        if forward {
            self.rope.chars_at(p).take(Self::SCAN).enumerate().find_map(|(i, x)| step(p + i, x))
        } else {
            let mut it = self.rope.chars_at(p + 1);
            (0..=p.min(Self::SCAN)).find_map(|i| step(p - i, it.prev()?))
        }
    }

    fn enclosing_open(&self, p: usize) -> Option<usize> {
        let mut it = self.rope.chars_at(p);
        let mut depth = 0i32;
        for i in 1..=p.min(Self::SCAN) {
            match it.prev()? {
                ')' | ']' | '}' => depth += 1,
                '(' | '[' | '{' => { if depth == 0 { return Some(p - i); } depth -= 1; }
                _ => {}
            }
        }
        None
    }

    /// Brackets to highlight around the main caret.
    pub fn bracket_pair(&self) -> Option<(usize, usize)> {
        let h = self.main().head;
        [h.checked_sub(1), Some(h)].into_iter().flatten().find_map(|p| self.matching(p).map(|q| (p, q)))
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Class { Space, Word, Punct }

fn class(c: char) -> Class {
    if c.is_whitespace() { Class::Space } else if c.is_alphanumeric() || c == '_' { Class::Word } else { Class::Punct }
}

pub fn char_width(c: char, col: usize, tab: usize) -> usize {
    match c {
        '\t' => tab - col % tab,
        c => unicode_width::UnicodeWidthChar::width(c).unwrap_or(1),
    }
}

/// Where a position ends up after `edits`, which must be sorted.
pub fn shift_pos(p: usize, edits: &[Edit]) -> usize {
    let mut d = 0isize;
    for e in edits {
        if e.range.start > p { break; }
        let n = e.text.chars().count();
        if p < e.range.end {
            return e.range.start.wrapping_add_signed(d) + (p - e.range.start).min(n);
        }
        d += n as isize - e.range.len() as isize;
    }
    p.wrapping_add_signed(d)
}

pub fn detect_indent(text: &str) -> Option<Indent> {
    let (mut tabs, mut prev) = (0, 0usize);
    let mut widths = [0usize; 9];
    for l in text.lines().take(2000).filter(|l| !l.trim().is_empty()) {
        if l.starts_with('\t') { tabs += 1; continue; }
        let n = l.len() - l.trim_start_matches(' ').len();
        let d = n.abs_diff(prev);
        if (2..=8).contains(&d) { widths[d] += 1; }
        prev = n;
    }
    let (w, n) = widths.iter().enumerate().max_by_key(|(w, n)| (**n, usize::MAX - w)).map(|(w, n)| (w, *n))?;
    if tabs > n { Some(Indent { width: 4, tabs: true }) } else if n > 0 { Some(Indent { width: w, tabs: false }) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(t: &str, sels: &[(usize, usize)]) -> Buffer {
        let mut b = Buffer::new(t);
        b.set_sels(sels.iter().map(|s| Sel::new(s.0, s.1)).collect());
        b
    }

    #[test]
    fn multi_cursor_typing_is_one_undo_step() {
        let mut b = buf("a\nb\nc", &[(1, 1), (3, 3), (5, 5)]);
        b.type_char('x', true);
        b.type_char('y', true);
        assert_eq!(b.text(), "axy\nbxy\ncxy");
        assert!(b.undo());
        assert_eq!(b.text(), "a\nb\nc");
        assert!(!b.modified());
        assert!(b.redo());
        assert_eq!(b.text(), "axy\nbxy\ncxy");
        assert_eq!(b.sels().len(), 3);
    }

    #[test]
    fn saving_mid_typing_keeps_flag_correct() {
        let mut b = Buffer::new("");
        b.type_char('a', false);
        let r = b.revision();
        b.type_char('b', false);
        b.mark_saved(r); // the save of "a" completed after "b" was typed
        assert!(b.modified());
        b.type_char('c', false);
        b.undo();
        assert!(b.modified() || b.text() == "a");
    }

    #[test]
    fn pairs_and_newlines() {
        let mut b = Buffer::new("");
        b.type_char('{', true);
        assert_eq!(b.text(), "{}");
        b.newline();
        assert_eq!(b.text(), "{\n    \n}");
        b.type_char('(', true);
        b.type_char(')', true);
        assert_eq!(b.text(), "{\n    ()\n}");
        let mut b = buf("don", &[(3, 3)]);
        b.type_char('\'', true);
        assert_eq!(b.text(), "don'");
        let mut b = buf("()", &[(1, 1)]);
        b.delete(Motion::Left);
        assert_eq!(b.text(), "");
    }

    #[test]
    fn graphemes_and_words() {
        let mut b = buf("e\u{301}👨‍👩‍👧x", &[(0, 0)]);
        b.move_sels(Motion::Right, false, |l, _| l);
        assert_eq!(b.main().head, 2);
        b.move_sels(Motion::Right, false, |l, _| l);
        assert_eq!(b.main().head, 7);
        b.delete(Motion::Left);
        assert_eq!(b.text(), "e\u{301}x");
        let mut b = buf("foo.bar  baz", &[(0, 0)]);
        let stops: Vec<usize> = (0..4).map(|_| { b.move_sels(Motion::WordRight, false, |l, _| l); b.main().head }).collect();
        assert_eq!(stops, [3, 4, 7, 12]);
    }

    #[test]
    fn line_operations() {
        let mut b = buf("a\nb\nc", &[(2, 2)]);
        b.move_lines(true);
        assert_eq!((b.text().as_str(), b.main().head), ("a\nc\nb", 4));
        b.move_lines(false);
        assert_eq!((b.text().as_str(), b.main().head), ("a\nb\nc", 2));
        b.duplicate();
        assert_eq!(b.text(), "a\nb\nb\nc");
        b.delete_lines();
        assert_eq!(b.text(), "a
b
c");
        b.delete_lines();
        assert_eq!(b.text(), "a
b");
        let mut b = buf("  x\n  y", &[(0, 7)]);
        b.toggle_comment("//");
        assert_eq!(b.text(), "  // x\n  // y");
        b.toggle_comment("//");
        assert_eq!(b.text(), "  x\n  y");
        b.join_lines();
        assert_eq!(b.text(), "  x y");
    }

    #[test]
    fn occurrences() {
        let mut b = buf("foo foo foo", &[(1, 1)]);
        b.select_next_occurrence();
        b.select_next_occurrence();
        b.insert("z", Group::Single);
        assert_eq!(b.text(), "z z foo");
    }

    /// Random edits must agree with a plain string and undo perfectly.
    #[test]
    fn fuzz_against_model() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(3);
        for _ in 0..60 {
            let start = "héllo\n\twörld {a}\r\n日本\n";
            let mut b = Buffer::new(start);
            let mut lines = b.lines();
            for _ in 0..80 {
                let n = b.len();
                let v = (0..rng.random_range(1..4)).map(|_| Sel::new(rng.random_range(0..=n), rng.random_range(0..=n))).collect();
                b.set_sels(v);
                match rng.random_range(0..14) {
                    0 => b.newline(), 1 => b.delete(Motion::Left), 2 => b.delete(Motion::WordRight), 3 => b.tab(),
                    4 => b.move_lines(rng.random()), 5 => b.duplicate(), 6 => b.toggle_comment("#"), 7 => b.join_lines(),
                    8 => { b.undo(); } 9 => { b.redo(); } 10 => b.unindent_lines(), 11 => b.set_text("x\nhéllo\ny\n"),
                    12 => b.delete(Motion::LineEnd),
                    _ => b.type_char(*['a', '(', '"', '}', '\n'].get(rng.random_range(0..5)).unwrap(), true),
                }
                for c in b.take_changes() { lines = lines + c.new_lines - c.old_lines; }
                assert_eq!(lines, b.lines());
                assert!(b.sels().iter().all(|s| s.end() <= b.len()));
            }
            while b.undo() {}
            assert_eq!(b.text(), start);
        }
    }
}
