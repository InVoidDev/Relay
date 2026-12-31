//! How editor panes divide the window: a tree of nested splits.

use serde::{Deserialize, Serialize};

/// Leaves are indices into a list of panes and always form `0..len`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    Pane(usize),
    /// Children side by side with their share of the width.
    Columns(Vec<(f32, Split)>),
    /// Children stacked with their share of the height.
    Rows(Vec<(f32, Split)>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area { pub x: f32, pub y: f32, pub w: f32, pub h: f32 }

/// A movable edge: between children `index` and `index + 1` of the split at `path`.
#[derive(Clone, Debug, PartialEq)]
pub struct Edge { pub path: Vec<usize>, pub index: usize, pub rows: bool, pub at: Area, pub length: f32 }

impl Default for Split { fn default() -> Self { Split::Pane(0) } }

impl Split {
    /// Panes of equal size in one direction.
    pub fn even(n: usize, rows: bool) -> Self {
        if n <= 1 { return Split::Pane(0); }
        let c = (0..n).map(|i| (1.0 / n as f32, Split::Pane(i))).collect();
        if rows { Split::Rows(c) } else { Split::Columns(c) }
    }

    fn children(&self) -> Option<(bool, &Vec<(f32, Split)>)> {
        match self { Split::Pane(_) => None, Split::Columns(c) => Some((false, c)), Split::Rows(c) => Some((true, c)) }
    }
    fn children_mut(&mut self) -> Option<&mut Vec<(f32, Split)>> {
        match self { Split::Pane(_) => None, Split::Columns(c) | Split::Rows(c) => Some(c) }
    }

    /// Panes in reading order.
    pub fn panes(&self) -> Vec<usize> {
        match self { Split::Pane(i) => vec![*i], Split::Columns(c) | Split::Rows(c) => c.iter().flat_map(|c| c.1.panes()).collect() }
    }

    /// Whether this describes exactly `n` panes with usable sizes.
    pub fn is_valid(&self, n: usize) -> bool {
        fn sane(s: &Split) -> bool { s.children().is_none_or(|(_, c)| c.len() > 1 && c.iter().all(|(w, s)| w.is_finite() && *w > 0.0 && sane(s))) }
        let mut p = self.panes();
        p.sort_unstable();
        p.into_iter().eq(0..n) && sane(self)
    }

    /// Divides one pane in two; all others keep their place. The new pane gets
    /// index `new` and follows the old one.
    pub fn split(&mut self, pane: usize, rows: bool, new: usize) { self.insert(pane, rows, new, false); }
    /// Like `split`; with `before` the new pane is above or left of the old one.
    pub fn insert(&mut self, pane: usize, rows: bool, new: usize, before: bool) {
        let same = matches!((&*self, rows), (Split::Columns(_), false) | (Split::Rows(_), true));
        match self {
            Split::Pane(i) if *i == pane => {
                let mut c = vec![(0.5, Split::Pane(pane)), (0.5, Split::Pane(new))];
                if before { c.reverse(); }
                *self = if rows { Split::Rows(c) } else { Split::Columns(c) };
            }
            Split::Pane(_) => {}
            Split::Columns(c) | Split::Rows(c) => {
                // Along the same direction no further nesting is needed.
                let at = c.iter().position(|c| c.1 == Split::Pane(pane)).filter(|_| same);
                if let Some(i) = at {
                    c[i].0 /= 2.0;
                    c.insert(if before { i } else { i + 1 }, (c[i].0, Split::Pane(new)));
                } else { for x in c { x.1.insert(pane, rows, new, before); } }
            }
        }
    }

    /// Takes a pane out; its neighbours in the same split share the space, and
    /// higher indices move down by one. The last pane stays.
    pub fn remove(&mut self, pane: usize) {
        if matches!(self, Split::Pane(_)) { return; }
        self.cut(pane);
        self.shift(pane);
    }
    fn cut(&mut self, pane: usize) {
        let Some(c) = self.children_mut() else { return };
        if let Some(i) = c.iter().position(|c| c.1 == Split::Pane(pane)) {
            c.remove(i);
            let total: f32 = c.iter().map(|c| c.0).sum();
            for x in c.iter_mut() { x.0 /= total; }
        } else { for x in c.iter_mut() { x.1.cut(pane); } }
        if c.len() == 1 { *self = c.pop().unwrap().1; }
        self.flatten();
    }
    /// Merges a child that divides the same direction as its parent.
    fn flatten(&mut self) {
        let rows = matches!(self, Split::Rows(_));
        let Some(c) = self.children_mut() else { return };
        let old = std::mem::take(c);
        for (w, s) in old {
            match s {
                Split::Rows(g) if rows => c.extend(g.into_iter().map(|(k, s)| (w * k, s))),
                Split::Columns(g) if !rows => c.extend(g.into_iter().map(|(k, s)| (w * k, s))),
                s => c.push((w, s)),
            }
        }
    }
    fn shift(&mut self, removed: usize) {
        match self { Split::Pane(i) => if *i > removed { *i -= 1 }, Split::Columns(c) | Split::Rows(c) => for x in c { x.1.shift(removed); } }
    }

    /// The area of every pane, by index, and the edges between them.
    pub fn place(&self, all: Area) -> (Vec<Area>, Vec<Edge>) {
        let (mut areas, mut edges) = (vec![all; self.panes().len()], Vec::new());
        self.place_in(all, &mut Vec::new(), &mut areas, &mut edges);
        (areas, edges)
    }
    fn place_in(&self, a: Area, path: &mut Vec<usize>, areas: &mut [Area], edges: &mut Vec<Edge>) {
        let (rows, c) = match self { Split::Pane(i) => { if let Some(x) = areas.get_mut(*i) { *x = a; } return; } s => s.children().unwrap() };
        let length = if rows { a.h } else { a.w };
        let (mut from, mut share) = (0.0, 0.0);
        for (i, (w, s)) in c.iter().enumerate() {
            share += w;
            // Whole pixels, so that no gaps appear between panes.
            let end = if i + 1 == c.len() { length } else { (share * length).round().min(length) };
            let sub = if rows { Area { y: a.y + from, h: end - from, ..a } } else { Area { x: a.x + from, w: end - from, ..a } };
            path.push(i);
            s.place_in(sub, path, areas, edges);
            path.pop();
            from = end;
            if i + 1 < c.len() {
                let at = if rows { Area { y: a.y + from, h: 0.0, ..a } } else { Area { x: a.x + from, w: 0.0, ..a } };
                edges.push(Edge { path: path.clone(), index: i, rows, at, length });
            }
        }
    }

    /// Moves one edge by `delta` pixels; only the two parts beside it change.
    pub fn drag(&mut self, e: &Edge, delta: f32, min: f32) {
        let mut s = self;
        for i in &e.path {
            let Some(next) = s.children_mut().and_then(|c| c.get_mut(*i)) else { return };
            s = &mut next.1;
        }
        let Some(c) = s.children_mut().filter(|c| e.index + 1 < c.len()) else { return };
        if e.length <= 0.0 { return; }
        let both = c[e.index].0 + c[e.index + 1].0;
        let min = (min / e.length).min(both / 2.0);
        let w = (c[e.index].0 + delta / e.length).clamp(min, both - min);
        (c[e.index].0, c[e.index + 1].0) = (w, both - w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ALL: Area = Area { x: 0.0, y: 0.0, w: 1000.0, h: 600.0 };
    fn a(x: f32, y: f32, w: f32, h: f32) -> Area { Area { x, y, w, h } }

    #[test]
    fn splitting_divides_only_the_chosen_pane() {
        // Down, then right in the upper pane: two above, one below.
        let mut s = Split::default();
        s.split(0, true, 1);
        s.split(0, false, 2);
        assert_eq!(s.place(ALL).0, [a(0., 0., 500., 300.), a(0., 300., 1000., 300.), a(500., 0., 500., 300.)]);
        assert_eq!(s.panes(), [0, 2, 1]);
        // Right, then down in the right pane: one left, two right.
        let mut s = Split::default();
        s.split(0, false, 1);
        s.split(1, true, 2);
        assert_eq!(s.place(ALL).0, [a(0., 0., 500., 600.), a(500., 0., 500., 300.), a(500., 300., 500., 300.)]);
        // A third level, elsewhere, moves none of them.
        let before = s.place(ALL).0;
        s.split(2, false, 3);
        s.split(3, true, 4);
        let after = s.place(ALL).0;
        assert_eq!((after[0], after[1]), (before[0], before[1]));
        assert_eq!(after[4], a(750., 450., 250., 150.));
        assert!(s.is_valid(5));
    }

    #[test]
    fn same_direction_halves_the_pane() {
        let mut s = Split::even(2, false);
        s.split(0, false, 2);
        assert_eq!(s.place(ALL).0, [a(0., 0., 250., 600.), a(500., 0., 500., 600.), a(250., 0., 250., 600.)]);
        assert!(matches!(&s, Split::Columns(c) if c.len() == 3));
    }

    #[test]
    fn a_pane_can_be_inserted_before_another() {
        let mut s = Split::default();
        s.insert(0, false, 1, true);
        assert_eq!(s.panes(), [1, 0]);
        s.insert(0, false, 2, true);
        s.insert(0, true, 3, true);
        assert_eq!(s.panes(), [1, 2, 3, 0]);
        assert_eq!(s.place(ALL).0, [a(750., 300., 250., 300.), a(0., 0., 500., 600.), a(500., 0., 250., 600.), a(750., 0., 250., 300.)]);
        assert!(s.is_valid(4));
    }

    #[test]
    fn closing_keeps_the_rest() {
        let mut s = Split::default();
        s.split(0, true, 1);
        s.split(0, false, 2);
        s.drag(&Edge { path: vec![], index: 0, rows: true, at: ALL, length: 600.0 }, 90.0, 50.0);
        let mut t = s.clone();
        t.remove(0);
        assert_eq!(t.place(ALL).0, [a(0., 390., 1000., 210.), a(0., 0., 1000., 390.)], "sizes survive, indices close up");
        assert!(t.is_valid(2));
        s.remove(1);
        assert_eq!(s, Split::Columns(vec![(0.5, Split::Pane(0)), (0.5, Split::Pane(1))]));
        s.remove(1);
        s.remove(0);
        assert_eq!(s, Split::Pane(0), "the last pane stays");
    }

    #[test]
    fn collapsed_levels_merge_with_their_parent() {
        // Columns [0, Rows [1, Columns [2, 3]]]: without 1 all are columns.
        let mut s = Split::Columns(vec![(0.5, Split::Pane(0)), (0.5, Split::Rows(vec![(0.5, Split::Pane(1)), (0.5, Split::even(2, false))]))]);
        if let Split::Columns(c) = &mut s && let Split::Rows(r) = &mut c[1].1 { r[1].1 = Split::Columns(vec![(0.5, Split::Pane(2)), (0.5, Split::Pane(3))]); }
        s.remove(1);
        assert_eq!(s, Split::Columns(vec![(0.5, Split::Pane(0)), (0.25, Split::Pane(1)), (0.25, Split::Pane(2))]));
    }

    #[test]
    fn edges_move_two_neighbours_only() {
        let mut s = Split::even(3, false);
        let edges = s.place(ALL).1;
        assert_eq!(edges.len(), 2);
        s.drag(&edges[0], 100.0, 60.0);
        let p = s.place(ALL).0;
        assert_eq!((p[0].w, p[1].w), (433.0, 234.0));
        assert_eq!(p[2].x, 667.0);
        s.drag(&edges[0], 5000.0, 60.0);
        let p = s.place(ALL).0;
        assert_eq!((p[1].w, p[2].x), (60.0, 667.0), "the minimum holds");
        // A nested edge leaves the outer division alone.
        let mut s = Split::default();
        s.split(0, true, 1);
        s.split(0, false, 2);
        let e = s.place(ALL).1.into_iter().find(|e| !e.rows).unwrap();
        s.drag(&e, -200.0, 60.0);
        assert_eq!(s.place(ALL).0, [a(0., 0., 300., 300.), a(0., 300., 1000., 300.), a(300., 0., 700., 300.)]);
    }

    #[test]
    fn stored_layouts_are_checked() {
        let mut s = Split::default();
        s.split(0, true, 1);
        s.split(0, false, 2);
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Split>(&j).unwrap(), s);
        assert!(!s.is_valid(2) && !s.is_valid(4));
        assert!(!Split::Columns(vec![(0.5, Split::Pane(0)), (0.5, Split::Pane(0))]).is_valid(2));
        assert!(!Split::Rows(vec![(0.0, Split::Pane(0)), (1.0, Split::Pane(1))]).is_valid(2));
    }
}
