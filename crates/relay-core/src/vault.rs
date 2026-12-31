//! A local, encrypted store for credentials.
//!
//! A random data key encrypts the contents (XChaCha20-Poly1305). That key is
//! itself encrypted with a key derived from the master password (Argon2id),
//! and, only if the user asks, also placed in the operating system's keychain
//! so that Relay can reconnect without prompting.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce, aead::{Aead, Payload}};
use russh::keys::{PrivateKey, ssh_key::LineEnding};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("the master password is incorrect")]
    WrongPassword,
    #[error("the vault is locked")]
    Locked,
    #[error("the vault file was changed by something else since it was unlocked, so nothing was written. Lock the vault and unlock it again")]
    Changed,
    #[error("the vault file is damaged")]
    Damaged,
    #[error("a vault already exists")]
    Exists,
    #[error("the passphrase is incorrect")]
    WrongPassphrase,
    #[error("this is not a supported SSH private key")]
    BadKey,
    #[error("the system keychain is unavailable: {0}")]
    Keychain(String),
    #[error("cannot access the vault file: {0}")]
    Io(#[from] std::io::Error),
}

type Result<T> = std::result::Result<T, VaultError>;

/// Text that is wiped from memory and never printed.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self { Self(s.into()) }
    pub fn expose(&self) -> &str { &self.0 }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("<secret>") }
}

/// Credentials that several servers can share.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Identity {
    pub id: String,
    pub name: String,
    /// Overrides the profile's user when set.
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: Option<Secret>,
    /// OpenSSH or PEM text, exactly as imported.
    #[serde(default)]
    pub private_key: Option<Secret>,
    #[serde(default)]
    pub passphrase: Option<Secret>,
    /// Shown in the interface without unlocking anything further.
    #[serde(default)]
    pub public_key: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Contents {
    identities: Vec<Identity>,
    /// Saved passwords by host profile id.
    #[serde(default)]
    passwords: std::collections::BTreeMap<String, Secret>,
    /// Where each of them may be sent, see `HostProfile::endpoint`. Those of
    /// earlier versions get theirs when they are used next.
    #[serde(default)]
    endpoints: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    nonce: String,
    data: String,
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    /// Distinguishes keychain entries of different vaults.
    id: String,
    salt: String,
    memory_kib: u32,
    iterations: u32,
    lanes: u32,
    key: Sealed,
    contents: Sealed,
}

type Key = Zeroizing<[u8; 32]>;

pub struct Vault {
    path: PathBuf,
    open: Option<(Key, Contents)>,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    use rand::TryRngCore;
    rand::rngs::OsRng.try_fill_bytes(&mut b).expect("system randomness");
    b
}

pub fn new_id() -> String {
    random::<8>().iter().map(|b| format!("{b:02x}")).collect()
}

fn seal(key: &Key, aad: &str, data: &[u8]) -> Sealed {
    let nonce = random::<24>();
    let c = XChaCha20Poly1305::new(key.as_slice().into());
    let data = c.encrypt(XNonce::from_slice(&nonce), Payload { msg: data, aad: aad.as_bytes() }).expect("encryption");
    Sealed { nonce: B64.encode(nonce), data: B64.encode(data) }
}

fn unseal(key: &Key, aad: &str, s: &Sealed) -> Option<Zeroizing<Vec<u8>>> {
    let nonce = B64.decode(&s.nonce).ok().filter(|n| n.len() == 24)?;
    let data = B64.decode(&s.data).ok()?;
    let c = XChaCha20Poly1305::new(key.as_slice().into());
    c.decrypt(XNonce::from_slice(&nonce), Payload { msg: &data, aad: aad.as_bytes() }).ok().map(Zeroizing::new)
}

fn derive(password: &str, f: &File) -> Result<Key> {
    let salt = B64.decode(&f.salt).map_err(|_| VaultError::Damaged)?;
    // Bounds stop a tampered file from exhausting memory.
    if f.memory_kib > 1 << 20 || f.iterations > 64 {
        return Err(VaultError::Damaged);
    }
    let p = Params::new(f.memory_kib, f.iterations, f.lanes, Some(32)).map_err(|_| VaultError::Damaged)?;
    let mut k = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, p)
        .hash_password_into(password.as_bytes(), &salt, k.as_mut())
        .map_err(|_| VaultError::Damaged)?;
    Ok(k)
}

impl Vault {
    pub fn at(config: &Path) -> Self {
        Self { path: config.join("vault.json"), open: None }
    }
    pub fn exists(&self) -> bool { self.path.exists() }
    pub fn unlocked(&self) -> bool { self.open.is_some() }
    pub fn lock(&mut self) { self.open = None; }

    fn file(&self) -> Result<File> {
        serde_json::from_slice(&std::fs::read(&self.path)?).map_err(|_| VaultError::Damaged)
    }

    /// Slow by design: call from a worker thread.
    pub fn create(&mut self, password: &str) -> Result<()> {
        if self.exists() {
            return Err(VaultError::Exists);
        }
        let (key, contents) = (Zeroizing::new(random()), Contents::default());
        self.write(&key, &contents, password, new_id())?;
        self.open = Some((key, contents));
        Ok(())
    }

    fn write(&self, key: &Key, contents: &Contents, password: &str, id: String) -> Result<()> {
        let empty = || Sealed { nonce: String::new(), data: String::new() };
        let mut f = File {
            version: 1, id, salt: B64.encode(random::<16>()),
            memory_kib: 64 * 1024, iterations: 3, lanes: 1, key: empty(), contents: empty(),
        };
        f.key = seal(&derive(password, &f)?, "relay-vault-key", key.as_slice());
        let plain = Zeroizing::new(serde_json::to_vec(contents).map_err(|_| VaultError::Damaged)?);
        f.contents = seal(key, "relay-vault-contents", &plain);
        // What replaces the only copy must open again.
        let k = unseal(&derive(password, &f)?, "relay-vault-key", &f.key).ok_or(VaultError::Damaged)?;
        let k: Key = Zeroizing::new(k.as_slice().try_into().map_err(|_| VaultError::Damaged)?);
        if unseal(&k, "relay-vault-contents", &f.contents).is_none_or(|p| p != plain) { return Err(VaultError::Damaged); }
        Ok(crate::persist::save_json(&self.path, &f)?)
    }

    /// Slow by design: call from a worker thread.
    pub fn unlock(&mut self, password: &str) -> Result<()> {
        let f = self.file()?;
        let k = unseal(&derive(password, &f)?, "relay-vault-key", &f.key).ok_or(VaultError::WrongPassword)?;
        self.open_with(&f, &k)
    }

    fn open_with(&mut self, f: &File, key: &[u8]) -> Result<()> {
        let key: Key = Zeroizing::new(key.try_into().map_err(|_| VaultError::Damaged)?);
        let plain = unseal(&key, "relay-vault-contents", &f.contents).ok_or(VaultError::Damaged)?;
        let c = serde_json::from_slice(&plain).map_err(|_| VaultError::Damaged)?;
        self.open = Some((key, c));
        Ok(())
    }

    /// Slow by design: call from a worker thread. The data key changes too, so
    /// whoever had the old one, or the keychain entry, cannot read what is
    /// saved from now on. The caller renews or removes the keychain entry.
    pub fn change_password(&mut self, current: &str, new: &str) -> Result<()> {
        let (old, _) = self.open.as_ref().ok_or(VaultError::Locked)?;
        let f = self.file()?;
        let k = unseal(&derive(current, &f)?, "relay-vault-key", &f.key).ok_or(VaultError::WrongPassword)?;
        if k.as_slice() != old.as_slice() || unseal(old, "relay-vault-contents", &f.contents).is_none() { return Err(VaultError::Changed); }
        let key: Key = Zeroizing::new(random());
        self.write(&key, &self.open.as_ref().ok_or(VaultError::Locked)?.1, new, f.id)?;
        if let Some(o) = &mut self.open { o.0 = key; }
        Ok(())
    }

    /// Changes the contents, in memory only once that is on the disk.
    fn change(&mut self, f: impl FnOnce(&mut Contents)) -> Result<()> {
        let mut new = self.open.as_ref().ok_or(VaultError::Locked)?.1.clone();
        f(&mut new);
        self.save(&new)?;
        if let Some(o) = &mut self.open { o.1 = new; }
        Ok(())
    }

    fn save(&self, contents: &Contents) -> Result<()> {
        let (key, _) = self.open.as_ref().ok_or(VaultError::Locked)?;
        let mut f = self.file()?;
        // Otherwise the result could not be opened with any password.
        if unseal(key, "relay-vault-contents", &f.contents).is_none() { return Err(VaultError::Changed); }
        let plain = Zeroizing::new(serde_json::to_vec(contents).map_err(|_| VaultError::Damaged)?);
        f.contents = seal(key, "relay-vault-contents", &plain);
        Ok(crate::persist::save_json(&self.path, &f)?)
    }

    // ---- system keychain ------------------------------------------------

    fn keychain(&self) -> Result<keyring::Entry> {
        keyring::Entry::new("relay-vault", &self.file()?.id).map_err(|e| VaultError::Keychain(e.to_string()))
    }
    /// Lets this user account open the vault without the master password.
    pub fn remember(&self) -> Result<()> {
        let (key, _) = self.open.as_ref().ok_or(VaultError::Locked)?;
        let k = Zeroizing::new(B64.encode(key.as_slice()));
        self.keychain()?.set_password(&k).map_err(|e| VaultError::Keychain(e.to_string()))
    }
    pub fn forget(&self) -> Result<()> {
        match self.keychain()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(VaultError::Keychain(e.to_string())),
        }
    }
    pub fn unlock_from_keychain(&mut self) -> Result<()> {
        let k = Zeroizing::new(self.keychain()?.get_password().map_err(|e| VaultError::Keychain(e.to_string()))?);
        let key = Zeroizing::new(B64.decode(k.as_bytes()).map_err(|_| VaultError::Damaged)?);
        let f = self.file()?;
        self.open_with(&f, &key)
    }

    // ---- contents -------------------------------------------------------

    pub fn identities(&self) -> &[Identity] {
        self.open.as_ref().map_or(&[], |o| &o.1.identities)
    }
    pub fn identity(&self, id: &str) -> Option<&Identity> {
        self.identities().iter().find(|i| i.id == id)
    }
    /// Adds or replaces an identity after checking that its key can be used.
    pub fn put_identity(&mut self, mut i: Identity) -> Result<()> {
        if let Some(k) = &i.private_key {
            i.public_key = public_key(k, i.passphrase.as_ref())?;
        }
        self.change(|c| match c.identities.iter_mut().find(|x| x.id == i.id) {
            Some(x) => *x = i,
            None => c.identities.push(i),
        })
    }
    pub fn remove_identity(&mut self, id: &str) -> Result<()> { self.change(|c| c.identities.retain(|i| i.id != id)) }
    pub fn has_password(&self, host: &str) -> bool { self.open.as_ref().is_some_and(|o| o.1.passwords.contains_key(host)) }
    /// The password saved for a server, but only for where it was meant to go.
    pub fn password(&self, host: &str, endpoint: &str) -> Option<&Secret> {
        let c = &self.open.as_ref()?.1;
        c.passwords.get(host).filter(|_| c.endpoints.get(host).is_none_or(|e| e == endpoint))
    }
    /// Ties a password of an earlier version to a place, unless it is already.
    pub fn bind_password(&mut self, host: &str, endpoint: &str) -> Result<()> {
        let c = &self.open.as_ref().ok_or(VaultError::Locked)?.1;
        if !c.passwords.contains_key(host) || c.endpoints.contains_key(host) { return Ok(()); }
        self.change(|c| drop(c.endpoints.insert(host.into(), endpoint.into())))
    }
    pub fn set_password(&mut self, host: &str, endpoint: &str, p: Secret) -> Result<()> {
        self.change(|c| { c.passwords.insert(host.into(), p); c.endpoints.insert(host.into(), endpoint.into()); })
    }
    /// Does nothing, and writes nothing, if there is none.
    pub fn remove_password(&mut self, host: &str) -> Result<()> {
        if self.open.is_some() && !self.has_password(host) { return Ok(()); }
        self.change(|c| { c.passwords.remove(host); c.endpoints.remove(host); })
    }
}

/// Parses a private key, mapping failures to messages without key material.
pub fn parse_key(text: &Secret, pass: Option<&Secret>) -> Result<PrivateKey> {
    let pass = pass.map(Secret::expose).filter(|p| !p.is_empty());
    russh::keys::decode_secret_key(text.expose(), pass).map_err(|e| match e {
        russh::keys::Error::KeyIsEncrypted => VaultError::WrongPassphrase,
        _ if pass.is_some() || text.expose().contains("ENCRYPTED") => VaultError::WrongPassphrase,
        _ => VaultError::BadKey,
    })
}

fn public_key(text: &Secret, pass: Option<&Secret>) -> Result<String> {
    parse_key(text, pass)?.public_key().to_openssh().map_err(|_| VaultError::BadKey)
}

/// Generates an Ed25519 key in OpenSSH format, encrypted when a passphrase is given.
pub fn generate_ed25519(comment: &str, pass: Option<&Secret>) -> Result<Secret> {
    let mut rng = russh::keys::key::safe_rng();
    let mut k = PrivateKey::random(&mut rng, russh::keys::Algorithm::Ed25519).map_err(|_| VaultError::BadKey)?;
    k.set_comment(comment);
    if let Some(p) = pass.filter(|p| !p.is_empty()) {
        k = k.encrypt(&mut rng, p.expose()).map_err(|_| VaultError::BadKey)?;
    }
    Ok(Secret::new(k.to_openssh(LineEnding::LF).map_err(|_| VaultError::BadKey)?.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle() {
        let d = tempfile::tempdir().unwrap();
        let mut v = Vault::at(d.path());
        v.create("master").unwrap();
        let pass = Secret::new("key-pass");
        let key = generate_ed25519("me@relay", Some(&pass)).unwrap();
        let id = Identity { id: "i".into(), name: "work".into(), private_key: Some(key.clone()), passphrase: Some(pass), ..Default::default() };
        v.put_identity(id.clone()).unwrap();
        v.set_password("h1", "u@h:22", Secret::new("hunter2")).unwrap();
        assert!(v.identity("i").unwrap().public_key.starts_with("ssh-ed25519 "));

        let raw = std::fs::read_to_string(d.path().join("vault.json")).unwrap();
        for leak in ["hunter2", "key-pass", "work", "OPENSSH", "master"] {
            assert!(!raw.contains(leak), "{leak} stored in plaintext");
        }
        assert!(!format!("{:?} {:?}", v.identities(), v.password("h1", "u@h:22")).contains("hunter2"));

        let mut w = Vault::at(d.path());
        assert!(matches!(w.unlock("nope"), Err(VaultError::WrongPassword)));
        assert!(!w.unlocked());
        w.unlock("master").unwrap();
        assert_eq!(w.password("h1", "u@h:22").unwrap().expose(), "hunter2");
        let old = std::fs::read(d.path().join("vault.json")).unwrap();
        let old_key = w.open.as_ref().unwrap().0.clone();
        assert!(matches!(w.change_password("guess", "new"), Err(VaultError::WrongPassword)));
        assert_eq!(std::fs::read(d.path().join("vault.json")).unwrap(), old);
        w.change_password("master", "new").unwrap();
        // What opened the vault before is of no use for anything written later.
        let f = w.file().unwrap();
        assert!(unseal(&old_key, "relay-vault-contents", &f.contents).is_none() && *w.open.as_ref().unwrap().0 != *old_key);
        // An instance that still holds the old key destroys nothing.
        assert!(matches!(v.set_password("h2", "", Secret::default()), Err(VaultError::Changed)));
        w.set_password("h2", "", Secret::new("x")).unwrap();
        assert!(matches!(v.unlock("master"), Err(VaultError::WrongPassword)));
        w.unlock("new").unwrap();
        assert_eq!(w.identities().len(), 1);

        let bad = Identity { passphrase: Some(Secret::new("wrong")), ..id };
        assert!(matches!(w.put_identity(bad), Err(VaultError::WrongPassphrase)));
        assert!(matches!(w.create("x"), Err(VaultError::Exists)));
        // Files of earlier versions have the same form.
        std::fs::write(d.path().join("vault.json"), old).unwrap();
        w.unlock("master").unwrap();
        assert_eq!(w.password("h1", "u@h:22").unwrap().expose(), "hunter2");
    }

    #[test]
    fn tampering_is_detected() {
        let d = tempfile::tempdir().unwrap();
        let mut v = Vault::at(d.path());
        v.create("m").unwrap();
        let p = d.path().join("vault.json");
        let mut f: File = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        let mut c = B64.decode(&f.contents.data).unwrap();
        c[0] ^= 1;
        f.contents.data = B64.encode(c);
        crate::persist::save_json(&p, &f).unwrap();
        assert!(matches!(v.unlock("m"), Err(VaultError::Damaged)));
    }

    #[test]
    fn what_cannot_be_written_is_not_changed_either() {
        let d = tempfile::tempdir().unwrap();
        let mut v = Vault::at(d.path());
        v.create("m").unwrap();
        let key = generate_ed25519("a", None).unwrap();
        v.put_identity(Identity { id: "i".into(), name: "one".into(), private_key: Some(key), ..Default::default() }).unwrap();
        v.set_password("h", "u@h:22", Secret::new("p")).unwrap();
        // The file is gone, as if the disk had failed.
        std::fs::rename(d.path().join("vault.json"), d.path().join("away")).unwrap();
        assert!(v.put_identity(Identity { id: "i".into(), name: "two".into(), ..Default::default() }).is_err());
        assert!(v.remove_identity("i").is_err());
        assert!(v.set_password("h", "u@h:22", Secret::new("q")).is_err());
        assert!(v.remove_password("h").is_err());
        assert_eq!((v.identity("i").unwrap().name.as_str(), v.password("h", "u@h:22").unwrap().expose()), ("one", "p"));
        std::fs::rename(d.path().join("away"), d.path().join("vault.json")).unwrap();
        v.remove_password("h").unwrap();
        assert!(!v.has_password("h"));
    }

    #[test]
    fn passwords_go_only_where_they_belong() {
        let d = tempfile::tempdir().unwrap();
        let mut v = Vault::at(d.path());
        v.create("m").unwrap();
        v.set_password("h", "u@good:22", Secret::new("p")).unwrap();
        for other in ["u@bad:22", "u@good:2222", "root@good:22", ""] { assert!(v.password("h", other).is_none()); }
        assert!(v.password("h", "u@good:22").is_some());
        // One of an earlier version is tied to the first place it is used for.
        v.change(|c| c.endpoints.clear()).unwrap();
        assert!(v.password("h", "u@good:22").is_some());
        v.bind_password("h", "u@good:22").unwrap();
        v.bind_password("h", "u@bad:22").unwrap();
        assert!(v.password("h", "u@bad:22").is_none() && v.password("h", "u@good:22").is_some());
        let mut w = Vault::at(d.path());
        w.unlock("m").unwrap();
        assert!(w.password("h", "u@bad:22").is_none() && w.password("h", "u@good:22").is_some());
    }
}
