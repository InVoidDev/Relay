//! Three-way, line-based merging that does not depend on Git.

use similar::{Algorithm, DiffOp, TextDiff};
use std::ops::Range;

/// Replaces `base` lines with `new` lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub base: Range<usize>,
    pub new: Range<usize>,
}

/// Splits into lines, keeping terminators, so that joining is lossless.
pub fn lines(s: &str) -> Vec<&str> {
    s.split_inclusive('\n').collect()
}

/// Line hunks turning `a` into `b`.
pub fn diff(a: &[&str], b: &[&str]) -> Vec<Hunk> {
    similar::capture_diff_slices(Algorithm::Histogram, a, b)
        .into_iter()
        .filter(|op| !matches!(op, DiffOp::Equal { .. }))
        .map(|op| Hunk { base: op.old_range(), new: op.new_range() })
        .collect()
}

fn alike(a: &str, b: &str) -> f32 {
    TextDiff::from_chars(a.trim(), b.trim()).ratio()
}

/// Breaks block replacements into line-to-line edits where lines correspond.
///
/// A plain diff reports "lines 1-3 were replaced" even when three lines were
/// each edited independently, which would turn one real conflict into three.
fn refine(a: &[&str], b: &[&str], hunks: Vec<Hunk>) -> Vec<Hunk> {
    const MAX_CELLS: usize = 2500;
    const MIN_RATIO: f32 = 0.5;
    let mut out = Vec::new();
    for h in hunks {
        let (n, m) = (h.base.len(), h.new.len());
        if n == 0 || m == 0 || (n == 1 && m == 1) || n * m > MAX_CELLS {
            out.push(h);
            continue;
        }
        // Alignment maximising total similarity.
        let sim: Vec<Vec<f32>> = (0..n)
            .map(|i| (0..m).map(|j| alike(a[h.base.start + i], b[h.new.start + j])).collect())
            .collect();
        let mut best = vec![vec![0f32; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                let pair = if sim[i][j] >= MIN_RATIO { sim[i][j] + best[i + 1][j + 1] } else { 0.0 };
                best[i][j] = pair.max(best[i + 1][j]).max(best[i][j + 1]);
            }
        }
        let (mut i, mut j) = (0, 0);
        let (mut gap_i, mut gap_j) = (0, 0);
        let mut flush = |gi: usize, i: usize, gj: usize, j: usize| {
            if gi < i || gj < j {
                out.push(Hunk {
                    base: h.base.start + gi..h.base.start + i,
                    new: h.new.start + gj..h.new.start + j,
                });
            }
        };
        while i < n && j < m {
            if sim[i][j] >= MIN_RATIO && best[i][j] == sim[i][j] + best[i + 1][j + 1] {
                flush(gap_i, i, gap_j, j);
                flush(i, i + 1, j, j + 1);
                i += 1;
                j += 1;
                (gap_i, gap_j) = (i, j);
            } else if best[i][j] == best[i + 1][j] {
                i += 1;
            } else {
                j += 1;
            }
        }
        flush(gap_i, n, gap_j, m);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkKind {
    Same,
    Local,
    Remote,
    /// Both sides made the identical change.
    Both,
    Conflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Base,
    Local,
    Remote,
    LocalThenRemote,
    RemoteThenLocal,
    /// The user edited the result by hand.
    Manual,
}

#[derive(Clone, Debug)]
pub struct Chunk {
    pub kind: ChunkKind,
    pub base: String,
    pub local: String,
    pub remote: String,
    /// `None` while a conflict awaits a decision.
    pub choice: Option<Choice>,
    /// First line of this chunk in the base, local and remote versions.
    pub starts: [usize; 3],
}

impl Chunk {
    fn text(&self, c: Choice) -> String {
        let concat = |a: &str, b: &str| {
            let sep = if a.is_empty() || a.ends_with('\n') || b.is_empty() { "" } else { "\n" };
            format!("{a}{sep}{b}")
        };
        match c {
            Choice::Base | Choice::Manual => self.base.clone(),
            Choice::Local => self.local.clone(),
            Choice::Remote => self.remote.clone(),
            Choice::LocalThenRemote => concat(&self.local, &self.remote),
            Choice::RemoteThenLocal => concat(&self.remote, &self.local),
        }
    }
}

/// Combines two descendants of `base` into an ordered list of chunks.
pub fn merge3(base: &str, local: &str, remote: &str) -> Vec<Chunk> {
    let (o, a, b) = (lines(base), lines(local), lines(remote));
    let ha = refine(&o, &a, diff(&o, &a));
    let hb = refine(&o, &b, diff(&o, &b));
    let mut out: Vec<Chunk> = Vec::new();
    let (mut ia, mut ib) = (0, 0);
    // Current line in base, local and remote.
    let mut pos = [0usize; 3];

    fn starts_first(x: &Hunk, y: &Hunk) -> bool {
        (x.base.start, x.base.end) <= (y.base.start, y.base.end)
    }
    fn touches(group: &Range<usize>, h: &Hunk) -> bool {
        if group.is_empty() && h.base.is_empty() {
            group.start == h.base.start
        } else {
            h.base.start < group.end && group.start < h.base.end
        }
    }

    loop {
        let first = match (ha.get(ia), hb.get(ib)) {
            (None, None) => break,
            (Some(x), None) => x,
            (None, Some(y)) => y,
            (Some(x), Some(y)) => if starts_first(x, y) { x } else { y },
        };
        let mut group = first.base.clone();
        let (sa, sb) = (ia, ib);
        loop {
            if ha.get(ia).is_some_and(|h| touches(&group, h) || h.base == group) {
                group.start = group.start.min(ha[ia].base.start);
                group.end = group.end.max(ha[ia].base.end);
                ia += 1;
            } else if hb.get(ib).is_some_and(|h| touches(&group, h) || h.base == group) {
                group.start = group.start.min(hb[ib].base.start);
                group.end = group.end.max(hb[ib].base.end);
                ib += 1;
            } else {
                break;
            }
        }
        let stable = group.start - pos[0];
        if stable > 0 {
            let t = o[pos[0]..group.start].concat();
            out.push(Chunk {
                kind: ChunkKind::Same, base: t.clone(), local: t.clone(), remote: t,
                choice: Some(Choice::Base), starts: pos,
            });
            pos.iter_mut().for_each(|p| *p += stable);
        }
        // Length of the group on one side, once that side's hunks are applied.
        let side_len = |hs: &[Hunk]| {
            group.len() + hs.iter().map(|h| h.new.len()).sum::<usize>() - hs.iter().map(|h| h.base.len()).sum::<usize>()
        };
        let (la, lb) = (side_len(&ha[sa..ia]), side_len(&hb[sb..ib]));
        let l = a[pos[1]..pos[1] + la].concat();
        let r = b[pos[2]..pos[2] + lb].concat();
        let (kind, choice) = if sb == ib {
            (ChunkKind::Local, Some(Choice::Local))
        } else if sa == ia {
            (ChunkKind::Remote, Some(Choice::Remote))
        } else if l == r {
            (ChunkKind::Both, Some(Choice::Local))
        } else {
            (ChunkKind::Conflict, None)
        };
        out.push(Chunk { kind, base: o[group.clone()].concat(), local: l, remote: r, choice, starts: pos });
        pos = [group.end, pos[1] + la, pos[2] + lb];
    }
    if pos[0] < o.len() {
        let t = o[pos[0]..].concat();
        out.push(Chunk {
            kind: ChunkKind::Same, base: t.clone(), local: t.clone(), remote: t,
            choice: Some(Choice::Base), starts: pos,
        });
    }
    out
}

/// An editable merge result whose chunks keep track of their text.
#[derive(Clone, Debug)]
pub struct MergeSession {
    pub chunks: Vec<Chunk>,
    /// Character range of each chunk in the result.
    pub ranges: Vec<Range<usize>>,
}

/// A replacement in the result document, in characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultEdit {
    pub range: Range<usize>,
    pub text: String,
}

impl MergeSession {
    /// Returns the session and the initially proposed result. Unresolved
    /// conflicts show the original text until the user decides.
    pub fn new(base: &str, local: &str, remote: &str) -> (Self, String) {
        let chunks = merge3(base, local, remote);
        let mut text = String::new();
        let mut ranges = Vec::new();
        let mut at = 0;
        for c in &chunks {
            let mut t = c.text(c.choice.unwrap_or(Choice::Base));
            // A side without a final newline must not glue onto the next chunk.
            if !text.is_empty() && !text.ends_with('\n') && !t.is_empty() {
                t.insert(0, '\n');
            }
            let n = t.chars().count();
            ranges.push(at..at + n);
            at += n;
            text.push_str(&t);
        }
        (Self { chunks, ranges }, text)
    }

    pub fn unresolved(&self) -> usize {
        self.chunks.iter().filter(|c| c.choice.is_none()).count()
    }

    /// Chooses a version for one chunk. The caller applies the returned edit
    /// to the result and reports it back through [`Self::edited`].
    pub fn choose(&mut self, i: usize, choice: Choice) -> Option<ResultEdit> {
        self.chunks[i].choice = Some(choice);
        if choice == Choice::Manual {
            return None;
        }
        let mut text = self.chunks[i].text(choice);
        let more = self.ranges[i + 1..].iter().any(|r| !r.is_empty());
        if more && !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        let range = self.ranges[i].clone();
        let n = text.chars().count();
        let delta = n as isize - range.len() as isize;
        self.ranges[i] = range.start..range.start + n;
        for r in &mut self.ranges[i + 1..] {
            *r = r.start.wrapping_add_signed(delta)..r.end.wrapping_add_signed(delta);
        }
        Some(ResultEdit { range, text })
    }

    /// Keeps chunk positions in step with a manual edit of the result.
    pub fn edited(&mut self, range: Range<usize>, inserted: usize) {
        let delta = inserted as isize - range.len() as isize;
        let mut claimed = false;
        for (c, r) in self.chunks.iter_mut().zip(&mut self.ranges) {
            let hits = if range.is_empty() {
                r.start <= range.start && range.start < r.end
            } else {
                range.start < r.end && r.start < range.end
            };
            if hits && c.kind != ChunkKind::Same {
                c.choice = Some(Choice::Manual);
            }
            let start = if r.start > range.start || (r.start == range.start && claimed) {
                r.start.max(range.end).wrapping_add_signed(delta)
            } else {
                r.start
            };
            let end = if r.end >= range.end && (hits || r.end > range.start) {
                r.end.wrapping_add_signed(delta)
            } else if r.end > range.start {
                range.start + inserted
            } else {
                r.end
            };
            claimed |= hits;
            *r = start..end.max(start);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const O: &str = "The sky is blue.\nThe sea is calm.\nThe sun is shining.\nThe birds are singing.\n";
    const L: &str = "The sky is blue.\nThe sea is calm.\nThe sun is setting.\nThe birds are singing.\nThe night is approaching.\n";
    const R: &str = "The sky is gray.\nThe sea is rough.\nThe sun is hidden.\nThe birds are singing.\n";

    fn kinds(c: &[Chunk]) -> Vec<ChunkKind> {
        c.iter().map(|c| c.kind).collect()
    }

    #[test]
    fn specification_example() {
        use ChunkKind::*;
        let c = merge3(O, L, R);
        assert_eq!(kinds(&c), [Remote, Remote, Conflict, Same, Local]);
        assert_eq!(c[2].base, "The sun is shining.\n");
        let (mut s, mut text) = MergeSession::new(O, L, R);
        assert_eq!(s.unresolved(), 1);
        let e = s.choose(2, Choice::LocalThenRemote).unwrap();
        apply(&mut text, &e);
        assert_eq!(
            text,
            "The sky is gray.\nThe sea is rough.\nThe sun is setting.\nThe sun is hidden.\n\
             The birds are singing.\nThe night is approaching.\n"
        );
        assert_eq!(s.unresolved(), 0);
        // Rejecting an automatic change restores the original line.
        let e = s.choose(0, Choice::Base).unwrap();
        apply(&mut text, &e);
        assert!(text.starts_with("The sky is blue.\nThe sea is rough.\n"));
    }

    fn apply(t: &mut String, e: &ResultEdit) {
        let mut c: Vec<char> = t.chars().collect();
        c.splice(e.range.clone(), e.text.chars());
        *t = c.into_iter().collect();
    }

    #[test]
    fn one_sided_and_identical() {
        for (l, r, want) in [(L, O, L), (O, R, R), (L, L, L), (O, O, O), ("", O, ""), (O, "", "")] {
            let (s, t) = MergeSession::new(O, l, r);
            assert_eq!((s.unresolved(), t.as_str()), (0, want));
        }
        let (s, _) = MergeSession::new("", "a\n", "b\n");
        assert_eq!(s.unresolved(), 1);
    }

    #[test]
    fn manual_edits_keep_later_chunks_addressable() {
        let (mut s, mut text) = MergeSession::new(O, L, R);
        let r = s.ranges[2].clone();
        let e = ResultEdit { range: r.start + 4..r.start + 7, text: "MOON!".into() };
        apply(&mut text, &e);
        s.edited(e.range, 5);
        assert_eq!(s.unresolved(), 0);
        let e = s.choose(4, Choice::Base).unwrap();
        apply(&mut text, &e);
        assert_eq!(text, "The sky is gray.\nThe sea is rough.\nThe MOON! is shining.\nThe birds are singing.\n");
    }

    /// Every chunk list must reproduce all three inputs exactly.
    #[test]
    fn random_inputs_are_reconstructed() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        for _ in 0..3000 {
            let base: Vec<String> = (0..rng.random_range(0..9)).map(|_| format!("w{}\n", rng.random_range(0..5))).collect();
            let mut mutate = || {
                let mut v = base.clone();
                for _ in 0..rng.random_range(0..4) {
                    let i = rng.random_range(0..=v.len());
                    match rng.random_range(0..3) {
                        0 => v.insert(i, format!("n{}\n", rng.random_range(0..5))),
                        1 if i < v.len() => drop(v.remove(i)),
                        _ if i < v.len() => v[i] = format!("w{}x\n", rng.random_range(0..5)),
                        _ => {}
                    }
                }
                let mut s = v.concat();
                if rng.random_bool(0.2) {
                    s.pop();
                }
                s
            };
            let (l, r) = (mutate(), mutate());
            let b = base.concat();
            let c = merge3(&b, &l, &r);
            assert_eq!(c.iter().map(|c| c.base.as_str()).collect::<String>(), b);
            assert_eq!(c.iter().map(|c| c.local.as_str()).collect::<String>(), l);
            assert_eq!(c.iter().map(|c| c.remote.as_str()).collect::<String>(), r);
            let (s, t) = MergeSession::new(&b, &l, &r);
            assert_eq!(s.ranges.last().map_or(0, |r| r.end), t.chars().count());
        }
    }
}
