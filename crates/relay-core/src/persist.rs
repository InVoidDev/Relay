//! Relay's own files: where they live and how they are written.

use serde::{Serialize, de::DeserializeOwned};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Dirs {
    /// Settings, workspaces, hosts and the vault.
    pub config: PathBuf,
    /// Recovery data and history, which contain document text.
    pub state: PathBuf,
}

impl Dirs {
    /// `RELAY_HOME` relocates everything, for portable installs and tests.
    pub fn discover() -> Self {
        if let Some(h) = std::env::var_os("RELAY_HOME").map(PathBuf::from) {
            return Self::at(&h);
        }
        let fallback = || PathBuf::from(".relay");
        Self {
            config: dirs::config_dir().map_or_else(fallback, |d| d.join("relay")),
            state: dirs::state_dir().or_else(dirs::data_local_dir).map_or_else(fallback, |d| d.join("relay")),
        }
    }
    pub fn at(root: &Path) -> Self {
        Self { config: root.join("config"), state: root.join("state") }
    }
    pub fn create(&self) -> std::io::Result<()> {
        private_dir(&self.config)?;
        private_dir(&self.state)
    }
}

/// Shows knowledge of `key` to someone who chose `challenge`, without telling it.
pub fn proof(key: &str, role: &str, challenge: &str) -> String {
    use hmac::Mac;
    let mut m = <hmac::Hmac<sha2::Sha256> as Mac>::new_from_slice(key.as_bytes()).expect("any length will do");
    m.update(format!("{role}\0{challenge}").as_bytes());
    m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// Creates a directory only the current user can enter.
pub fn private_dir(p: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(p)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Atomic replacement. Temporary files are created with owner-only access.
pub fn write_atomic(p: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_with(p, |w| w.write_all(data))
}

/// The same for content that is produced while it is written.
pub fn write_atomic_with(p: &Path, f: impl FnOnce(&mut dyn Write) -> std::io::Result<()>) -> std::io::Result<()> {
    let dir = p.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut t = std::io::BufWriter::with_capacity(64 << 10, tempfile::NamedTempFile::new_in(dir)?);
    f(&mut t)?;
    let t = t.into_inner().map_err(|e| e.into_error())?;
    t.as_file().sync_all()?;
    t.persist(p).map_err(|e| e.error)?;
    Ok(())
}

pub fn save_json<T: Serialize>(p: &Path, v: &T) -> std::io::Result<()> {
    write_atomic(p, &serde_json::to_vec_pretty(v)?)
}

/// Loads a file, setting a damaged one aside instead of silently replacing it.
pub fn load_json<T: DeserializeOwned + Default>(p: &Path) -> (T, Option<String>) {
    match std::fs::read(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (T::default(), None),
        Err(e) => (T::default(), Some(format!("Cannot read {}: {e}", p.display()))),
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(v) => (v, None),
            Err(e) => {
                let aside = p.with_extension("invalid.json");
                let _ = std::fs::copy(p, &aside);
                (T::default(), Some(format!("{} is not valid ({e}); using defaults. A copy was kept as {}", p.display(), aside.display())))
            }
        },
    }
}
