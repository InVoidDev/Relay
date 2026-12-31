//! A machine for tests that fails where a test wants it to.

use crate::local::LocalMachine;
use crate::machine::*;
use async_trait::async_trait;
use std::sync::Mutex;
use tokio::sync::{mpsc, watch};

/// What happens instead of an operation.
pub enum Fault {
    Fail(FsError),
    /// Writes only so many bytes, and then fails like this.
    Cut(usize, FsError),
    /// The machine answers `false`: it cannot do this.
    Cannot,
}

/// Is asked before each operation, with its name and path. It may also change
/// files, as others would do at that moment.
type Hook = Box<dyn FnMut(&str, &str) -> Option<Fault> + Send>;

pub struct Faulty { pub real: LocalMachine, id: MachineId, hook: Mutex<Hook> }

/// The same under another name, to have two of them.
#[allow(non_snake_case)]
pub fn Named(name: &str, mut f: Faulty) -> Faulty { f.id = MachineId(name.into()); f }

impl Faulty {
    pub fn new(hook: impl FnMut(&str, &str) -> Option<Fault> + Send + 'static) -> Self { Self { real: LocalMachine::default(), id: MachineId("faulty".into()), hook: Mutex::new(Box::new(hook)) } }
    fn ask(&self, op: &str, path: &str) -> FsResult<Option<Fault>> {
        match (self.hook.lock().unwrap())(op, path) { Some(Fault::Fail(e)) => Err(e), f => Ok(f) }
    }
}

#[async_trait]
impl Machine for Faulty {
    fn id(&self) -> &MachineId { &self.id }
    async fn stat(&self, path: &str) -> FsResult<Stat> { self.ask("stat", path)?; self.real.stat(path).await }
    async fn list(&self, path: &str) -> FsResult<Vec<Entry>> { self.ask("list", path)?; self.real.list(path).await }
    async fn read(&self, path: &str, limit: u64) -> FsResult<Vec<u8>> { self.ask("read", path)?; self.real.read(path, limit).await }
    async fn canonicalize(&self, path: &str) -> FsResult<String> { self.ask("canonicalize", path)?; self.real.canonicalize(path).await }
    async fn home(&self) -> FsResult<String> { self.real.home().await }
    async fn create_new(&self, path: &str, data: &[u8], mode: Option<u32>) -> FsResult<()> {
        match self.ask("create", path)? { Some(Fault::Cut(n, e)) => { self.real.create_new(path, &data[..n.min(data.len())], mode).await?; Err(e) } _ => self.real.create_new(path, data, mode).await }
    }
    async fn write_in_place(&self, path: &str, data: &[u8]) -> FsResult<()> {
        match self.ask("write", path)? { Some(Fault::Cut(n, e)) => { self.real.write_in_place(path, &data[..n.min(data.len())]).await?; Err(e) } _ => self.real.write_in_place(path, data).await }
    }
    async fn rename(&self, from: &str, to: &str) -> FsResult<()> { self.ask("rename", to)?; self.real.rename(from, to).await }
    async fn replace(&self, from: &str, to: &str) -> FsResult<bool> { if self.ask("replace", to)?.is_some() { return Ok(false); } self.real.replace(from, to).await }
    async fn mkdir(&self, path: &str) -> FsResult<()> { self.ask("mkdir", path)?; self.real.mkdir(path).await }
    async fn remove_file(&self, path: &str) -> FsResult<()> { self.ask("remove", path)?; self.real.remove_file(path).await }
    async fn remove_dir(&self, path: &str) -> FsResult<()> { self.ask("rmdir", path)?; self.real.remove_dir(path).await }
    async fn remove_tree(&self, path: &str) -> FsResult<()> { self.ask("remove_tree", path)?; self.real.remove_tree(path).await }
    async fn settle(&self, path: &str) -> FsResult<()> { self.ask("settle", path)?; self.real.settle(path).await }
    async fn keep_metadata(&self, old: &str, new: &str) -> FsResult<bool> { if self.ask("metadata", old)?.is_some() { return Ok(false); } self.real.keep_metadata(old, new).await }
    async fn open_read(&self, path: &str) -> FsResult<Reader> { self.ask("open", path)?; self.real.open_read(path).await }
    async fn open_write_new(&self, path: &str, mode: Option<u32>) -> FsResult<Writer> { self.ask("open_new", path)?; self.real.open_write_new(path, mode).await }
    async fn exec(&self, job: &Job) -> FsResult<ExecOutput> { self.real.exec(job).await }
    async fn spawn(&self, job: &Job, out: mpsc::Sender<ProcEvent>, cancel: watch::Receiver<bool>) -> FsResult<()> { self.real.spawn(job, out, cancel).await }
}
