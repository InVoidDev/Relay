//! Named workspaces spanning machines, and the session layout.

use crate::layout::Split;
use crate::machine::{Location, MachineId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    pub path: String,
    #[serde(default)]
    pub read_only: bool,
}

/// A file or folder that was made read-only, or writable within a read-only
/// folder. It holds for everything inside that has no mark of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub at: Location,
    pub read_only: bool,
}

/// A machine as a member of a workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub machine: MachineId,
    pub roots: Vec<Root>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabState {
    /// Key of the recovery snapshot, if the document had unsaved state.
    pub key: String,
    pub location: Option<Location>,
    pub cursor: usize,
    pub scroll_line: usize,
    /// The preview is open beside the source.
    #[serde(default)]
    pub preview: bool,
    /// The next file looked at takes the place of this tab.
    #[serde(default)]
    pub temporary: bool,
    /// A document or picture that is shown, not edited.
    #[serde(default)]
    pub view: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneState {
    pub tabs: Vec<TabState>,
    pub active: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub panes: Vec<PaneState>,
    pub active_pane: usize,
    /// How the panes divide the window; checked by `arrangement`.
    pub split: Option<Split>,
    /// Read from files of versions without nested splits: panes are stacked.
    #[serde(skip_serializing)]
    pub rows: bool,
    pub sidebar: bool,
    pub sidebar_width: f32,
    pub terminal: bool,
    pub terminal_height: f32,
    pub expanded: BTreeSet<Location>,
    /// Machines whose whole tree is collapsed.
    pub collapsed_machines: BTreeSet<MachineId>,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            panes: vec![PaneState::default()], active_pane: 0, split: None, rows: false, sidebar: true, sidebar_width: 230.0,
            terminal: false, terminal_height: 240.0, expanded: BTreeSet::new(), collapsed_machines: BTreeSet::new(),
        }
    }
}

impl Layout {
    /// The stored division, or an even one if it does not fit the panes.
    pub fn arrangement(&self) -> Split {
        let n = self.panes.len().max(1);
        self.split.clone().filter(|s| s.is_valid(n)).unwrap_or_else(|| Split::even(n, self.rows))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub members: Vec<Member>,
    /// What is read-only besides whole folders of the workspace.
    pub marks: Vec<Mark>,
    pub layout: Layout,
    /// Hosts that were connected when the workspace was last used.
    pub connected: BTreeSet<MachineId>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self { id: crate::vault::new_id(), name: "Untitled".into(), members: vec![], marks: vec![], layout: Layout::default(), connected: BTreeSet::new() }
    }
}

impl Workspace {
    pub fn member_mut(&mut self, m: &MachineId) -> &mut Member {
        if let Some(i) = self.members.iter().position(|x| x.machine == *m) {
            return &mut self.members[i];
        }
        self.members.push(Member { machine: m.clone(), roots: vec![] });
        // The local machine is always listed first.
        self.members.sort_by_key(|x| !x.machine.is_local());
        let i = self.members.iter().position(|x| x.machine == *m).unwrap();
        &mut self.members[i]
    }
    pub fn add_root(&mut self, l: &Location) {
        let m = self.member_mut(&l.machine);
        if !m.roots.iter().any(|r| r.path == l.path) {
            m.roots.push(Root { path: l.path.clone(), read_only: false });
        }
    }
    pub fn remove_root(&mut self, l: &Location) {
        if let Some(m) = self.members.iter_mut().find(|m| m.machine == l.machine) {
            m.roots.retain(|r| r.path != l.path);
        }
        self.layout.expanded.retain(|e| !e.is_within(l));
        // Another folder of the workspace may still show some of it.
        let roots: Vec<Location> = self.roots().collect();
        self.marks.retain(|m| !m.at.is_within(l) || roots.iter().any(|r| m.at.is_within(r)));
    }
    pub fn remove_machine(&mut self, m: &MachineId) {
        self.members.retain(|x| x.machine != *m);
        self.layout.expanded.retain(|e| e.machine != *m);
        self.marks.retain(|k| k.at.machine != *m);
    }
    pub fn roots(&self) -> impl Iterator<Item = Location> + '_ {
        self.members.iter().flat_map(|m| m.roots.iter().map(|r| Location::new(m.machine.clone(), r.path.clone())))
    }
    /// The innermost root containing a location.
    pub fn root_of(&self, l: &Location) -> Option<Location> {
        self.roots().filter(|r| l.is_within(r)).max_by_key(|r| r.path.len())
    }
    /// All marks, those of whole folders of the workspace included.
    fn all_marks(&self) -> impl Iterator<Item = (Location, bool)> + '_ {
        let roots = self.members.iter().flat_map(|m| m.roots.iter().filter(|r| r.read_only).map(|r| (Location::new(m.machine.clone(), r.path.clone()), true)));
        roots.chain(self.marks.iter().map(|m| (m.at.clone(), m.read_only)))
    }
    /// The nearest mark decides.
    pub fn is_read_only(&self, l: &Location) -> bool {
        self.all_marks().filter(|m| l.is_within(&m.0)).max_by_key(|m| m.0.path.len()).is_some_and(|m| m.1)
    }
    /// Something in this folder that is marked read-only by itself.
    pub fn read_only_inside(&self, l: &Location) -> Option<Location> {
        self.all_marks().find(|m| m.1 && m.0 != *l && m.0.is_within(l)).map(|m| m.0)
    }
    /// A folder made read-only is so with everything in it. Made writable, it
    /// leaves alone what is marked by itself.
    pub fn set_read_only(&mut self, l: &Location, on: bool) {
        self.marks.retain(|m| m.at != *l && !(on && !m.read_only && m.at.is_within(l)));
        let root = |w: &mut Self, on: bool| w.members.iter_mut().filter(|m| m.machine == l.machine).flat_map(|m| &mut m.roots).filter(|r| r.path == l.path).map(|r| r.read_only = on).count() > 0;
        root(self, false);
        // Only what differs from its surroundings needs a mark.
        if self.is_read_only(l) != on && !(on && root(self, true)) { self.marks.push(Mark { at: l.clone(), read_only: on }); }
    }
    /// Takes back every mark in a folder, and its own.
    pub fn allow_all(&mut self, l: &Location) {
        self.marks.retain(|m| !m.at.is_within(l));
        for m in self.members.iter_mut().filter(|m| m.machine == l.machine) { for r in m.roots.iter_mut().filter(|r| crate::path::is_within(&r.path, &l.path)) { r.read_only = false; } }
        self.set_read_only(l, false);
    }
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(config: &Path) -> std::io::Result<Self> {
        let dir = config.join("workspaces");
        crate::persist::private_dir(&dir)?;
        Ok(Self { dir })
    }
    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }
    pub fn save(&self, w: &Workspace) -> std::io::Result<()> {
        crate::persist::save_json(&self.file(&w.id), w)
    }
    pub fn load(&self, id: &str) -> Option<Workspace> {
        serde_json::from_slice(&std::fs::read(self.file(id)).ok()?).ok()
    }
    pub fn delete(&self, id: &str) {
        let _ = std::fs::remove_file(self.file(id));
    }
    /// Ids and names, sorted by name.
    pub fn list(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = std::fs::read_dir(&self.dir).into_iter().flatten().flatten()
            .filter_map(|e| serde_json::from_slice::<Workspace>(&std::fs::read(e.path()).ok()?).ok())
            .map(|w| (w.id, w.name)).collect();
        v.sort_by_key(|x| x.1.to_lowercase());
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_workspace_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path()).unwrap();
        let dev = MachineId("dev".into());
        let mut w = Workspace { name: "Hybrid".into(), ..Default::default() };
        w.add_root(&Location::new(dev.clone(), "/srv"));
        w.add_root(&Location::new(dev.clone(), "/srv/app"));
        w.add_root(&Location::local("/home/me"));
        w.members[1].roots[0].read_only = true;
        w.layout.expanded.insert(Location::new(dev.clone(), "/srv/app/x"));
        s.save(&w).unwrap();
        let w = s.load(&w.id).unwrap();
        assert!(w.members[0].machine.is_local());
        let f = Location::new(dev.clone(), "/srv/app/x/y");
        assert_eq!(w.root_of(&f).unwrap().path, "/srv/app");
        assert!(w.is_read_only(&f));
        assert!(!w.is_read_only(&Location::local("/srv/app/x")));
        assert_eq!(s.list(), [(w.id.clone(), "Hybrid".into())]);
    }

    #[test]
    fn anything_can_be_read_only() {
        let mut w = Workspace::default();
        let at = |p: &str| Location::local(p);
        w.add_root(&at("/p"));
        // A file, and nothing beside it.
        w.set_read_only(&at("/p/src/a.c"), true);
        assert_eq!(["/p", "/p/src", "/p/src/a.c", "/p/src/a.cc"].map(|p| w.is_read_only(&at(p))), [false, false, true, false]);
        assert!(!w.is_read_only(&Location::new(MachineId("dev".into()), "/p/src/a.c")));
        assert_eq!((w.read_only_inside(&at("/p/src")), w.read_only_inside(&at("/p/src/a.c")), w.read_only_inside(&at("/p/lib"))), (Some(at("/p/src/a.c")), None, None));
        // An exception in a read-only folder, until that is marked anew.
        w.set_read_only(&at("/p"), true);
        assert!(w.members[0].roots[0].read_only);
        w.set_read_only(&at("/p/src"), false);
        assert_eq!(["/p", "/p/x", "/p/src", "/p/src/b.c", "/p/src/a.c"].map(|p| w.is_read_only(&at(p))), [true, true, false, false, true]);
        let back: Workspace = serde_json::from_str(&serde_json::to_string(&w).unwrap()).unwrap();
        assert_eq!(back, w);
        w.set_read_only(&at("/p"), true);
        assert!(w.is_read_only(&at("/p/src/b.c")));
        // What was marked by itself stays so when its folder is writable again.
        w.set_read_only(&at("/p"), false);
        assert_eq!(["/p", "/p/src/b.c", "/p/src/a.c"].map(|p| w.is_read_only(&at(p))), [false, false, true]);
        w.allow_all(&at("/p"));
        assert!(!w.is_read_only(&at("/p/src/a.c")) && w.marks.is_empty());
        // No marks without need, and none of folders that were taken out.
        w.set_read_only(&at("/p/src"), false);
        assert!(w.marks.is_empty());
        w.set_read_only(&at("/p/src"), true);
        w.add_root(&at("/p/src"));
        w.remove_root(&at("/p"));
        assert!(w.is_read_only(&at("/p/src/b.c")));
        w.remove_root(&at("/p/src"));
        assert!(w.marks.is_empty());
    }

    #[test]
    fn layouts_of_earlier_versions_still_load() {
        let l: Layout = serde_json::from_str(r#"{"panes":[{"tabs":[],"active":0},{"tabs":[],"active":0}],"active_pane":1,"rows":true}"#).unwrap();
        assert_eq!(l.arrangement(), Split::even(2, true));
        let mut s = Split::default();
        s.split(0, true, 1);
        let l = Layout { split: Some(s.clone()), ..l };
        assert_eq!(serde_json::from_str::<Layout>(&serde_json::to_string(&l).unwrap()).unwrap().arrangement(), s);
    }
}
