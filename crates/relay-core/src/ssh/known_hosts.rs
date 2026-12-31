//! OpenSSH `known_hosts` lookup, including hashed names, wildcards and markers.

use super::KnownHosts;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use russh::keys::{HashAlg, PublicKey, parse_public_key_base64};
use std::io::Write;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Trusted,
    /// No key of any type is on record.
    Unknown,
    Changed { location: String },
    Revoked,
}

struct Record {
    key: PublicKey,
    revoked: bool,
    location: String,
}

fn canonical(host: &str, port: u16) -> String {
    let h = host.to_lowercase();
    if port == 22 { h } else { format!("[{h}]:{port}") }
}

fn glob(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => glob(&p[1..], s) || (!s.is_empty() && glob(p, &s[1..])),
        (Some(b'?'), Some(_)) => glob(&p[1..], &s[1..]),
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b) && glob(&p[1..], &s[1..]),
        _ => false,
    }
}

fn matches(patterns: &str, host: &str) -> bool {
    if let Some(rest) = patterns.strip_prefix("|1|") {
        let Some((salt, want)) = rest.split_once('|') else { return false };
        let (Ok(salt), Ok(want)) = (B64.decode(salt), B64.decode(want)) else { return false };
        let mut m = Hmac::<sha1::Sha1>::new_from_slice(&salt).expect("any key length");
        m.update(host.as_bytes());
        return m.verify_slice(&want).is_ok();
    }
    let mut hit = false;
    for p in patterns.split(',') {
        match p.strip_prefix('!') {
            Some(p) if glob(p.as_bytes(), host.as_bytes()) => return false,
            Some(_) => {}
            None => hit |= glob(p.as_bytes(), host.as_bytes()),
        }
    }
    hit
}

fn records(files: &KnownHosts, host: &str, port: u16) -> Vec<Record> {
    let host = canonical(host, port);
    let mut out = Vec::new();
    for path in std::iter::once(&files.own).chain(&files.system) {
        let Ok(text) = std::fs::read(path) else { continue };
        for (n, line) in String::from_utf8_lossy(&text).lines().enumerate() {
            let mut f = line.split_whitespace().peekable();
            let marker = f.next_if(|w| w.starts_with('@'));
            if marker == Some("@cert-authority") || f.peek().is_none_or(|w| w.starts_with('#')) {
                continue;
            }
            let (Some(hosts), Some(_), Some(key)) = (f.next(), f.next(), f.next()) else { continue };
            // Unsupported key types cannot be presented to us either.
            if let (true, Ok(key)) = (matches(hosts, &host), parse_public_key_base64(key)) {
                out.push(Record { key, revoked: marker == Some("@revoked"), location: format!("{}:{}", path.display(), n + 1) });
            }
        }
    }
    out
}

pub fn verify(files: &KnownHosts, host: &str, port: u16, key: &PublicKey) -> Verdict {
    let r = records(files, host, port);
    let same = |x: &&Record| x.key.key_data() == key.key_data();
    if r.iter().any(|x| x.revoked && same(&x)) {
        return Verdict::Revoked;
    }
    if r.iter().any(|x| !x.revoked && same(&x)) {
        return Verdict::Trusted;
    }
    // The server was asked for the types on record. One that answers with
    // another type does not have the key we know, which is no better than a
    // different key of the same type.
    let known = |same_type: bool| r.iter().find(|x| !x.revoked && (!same_type || x.key.algorithm() == key.algorithm()));
    match known(true).or_else(|| known(false)) {
        Some(x) => Verdict::Changed { location: x.location.clone() },
        None => Verdict::Unknown,
    }
}

pub fn is_weak(key: &PublicKey) -> bool {
    key.key_data().rsa().is_some_and(|k| k.n().as_bytes().iter().skip_while(|b| **b == 0).count() < 256)
}

/// Key types on record, so that the server is asked for one we can verify.
pub fn known_algorithms(files: &KnownHosts, host: &str, port: u16) -> Vec<russh::keys::Algorithm> {
    records(files, host, port).into_iter().filter(|r| !r.revoked).map(|r| r.key.algorithm()).collect()
}

pub fn learn(own: &Path, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
    let line = PublicKey::from(key.key_data().clone()).to_openssh().map_err(std::io::Error::other)?;
    if let Some(d) = own.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(own)?;
    writeln!(f, "{} {line}", canonical(host, port))
}

/// Removes a host from Relay's own file, never from the user's OpenSSH files.
pub fn forget(own: &Path, host: &str, port: u16) -> std::io::Result<bool> {
    let host = canonical(host, port);
    let text = std::fs::read_to_string(own).unwrap_or_default();
    let kept: String = text.lines().filter(|l| l.split_whitespace().next() != Some(&host)).map(|l| format!("{l}\n")).collect();
    let changed = kept.len() != text.len();
    if changed {
        crate::persist::write_atomic(own, kept.as_bytes())?;
    }
    Ok(changed)
}

pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{generate_ed25519, parse_key};

    fn key() -> PublicKey {
        parse_key(&generate_ed25519("", None).unwrap(), None).unwrap().public_key().clone()
    }

    #[test]
    fn verdicts() {
        let d = tempfile::tempdir().unwrap();
        let f = KnownHosts { own: d.path().join("own"), system: vec![d.path().join("sys")] };
        let (a, b) = (key(), key());
        assert_eq!(verify(&f, "h", 22, &a), Verdict::Unknown);
        learn(&f.own, "H", 2222, &a).unwrap();
        assert_eq!(verify(&f, "h", 2222, &a), Verdict::Trusted);
        assert_eq!(verify(&f, "h", 22, &a), Verdict::Unknown);
        assert!(matches!(verify(&f, "h", 2222, &b), Verdict::Changed { .. }));
        // A key of a type not on record is no reason to start over with trust.
        let other = |a| russh::keys::PrivateKey::random(&mut russh::keys::key::safe_rng(), a).unwrap().public_key().clone();
        let ecdsa = other(russh::keys::Algorithm::Ecdsa { curve: russh::keys::EcdsaCurve::NistP256 });
        assert!(matches!(verify(&f, "h", 2222, &ecdsa), Verdict::Changed { .. }));
        assert!(!is_weak(&a) && !is_weak(&ecdsa));
        assert!(forget(&f.own, "h", 2222).unwrap());
        assert_eq!(verify(&f, "h", 2222, &b), Verdict::Unknown);

        let line = |k: &PublicKey| k.to_openssh().unwrap();
        // A malformed line must not hide the ones after it.
        std::fs::write(&f.system[0], format!("x ssh-dss AAAA\n*.lan,!bad.lan {}\n@revoked * {}\n", line(&a), line(&b))).unwrap();
        assert_eq!(verify(&f, "nas.lan", 22, &a), Verdict::Trusted);
        assert_eq!(verify(&f, "bad.lan", 22, &a), Verdict::Unknown);
        assert_eq!(verify(&f, "nas.lan", 22, &b), Verdict::Revoked);
    }

    #[test]
    fn hashed_names_written_by_openssh() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("kh");
        let k = key();
        std::fs::write(&p, format!("nas.lan {}\n", k.to_openssh().unwrap())).unwrap();
        let Ok(o) = std::process::Command::new("ssh-keygen").args(["-H", "-f"]).arg(&p).output() else { return };
        assert!(o.status.success());
        assert!(std::fs::read_to_string(&p).unwrap().starts_with("|1|"));
        let f = KnownHosts { own: p, system: vec![] };
        assert_eq!(verify(&f, "nas.lan", 22, &k), Verdict::Trusted);
    }
}
