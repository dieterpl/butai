//! Who may come in: the keys already let in, and the one-time code that adds one.
//!
//! An SSH client offers its public keys before it is ever asked for a password.
//! So a machine that types the code has, in the same connection, already said
//! which keys are its own, and those are the keys to remember. That is the whole
//! of pairing: nothing is copied by hand, and every later connection is an
//! ordinary key login that never asks for anything.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey};
use serde::{Deserialize, Serialize};

/// How long a code is good for.
pub const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Wrong guesses before a code is thrown away. Forty bits and five tries.
const TRIES: u8 = 5;
/// No `0/O` or `1/I`: this is read off one screen and typed at another.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;

/// Where the service keeps its keys: `~/.butai/remote/`.
#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Code {
    code: String,
    /// Unix seconds.
    expires: u64,
    tries_left: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Right,
    Wrong,
}

impl Store {
    pub fn open() -> Result<Self> {
        Self::at(butai_protocol::paths::butai_dir().join("remote"))
    }

    pub fn at(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { dir })
    }

    /// This machine's host key, made the first time it is asked for.
    pub fn host_key(&self) -> Result<PrivateKey> {
        let path = self.dir.join("host_key");
        if let Ok(text) = std::fs::read_to_string(&path) {
            return PrivateKey::from_openssh(text)
                .with_context(|| format!("read {}", path.display()));
        }
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)?;
        self.write("host_key", &key.to_openssh(Default::default())?)?;
        Ok(key)
    }

    pub fn host_fingerprint(&self) -> Result<String> {
        Ok(self.host_key()?.public_key().fingerprint(HashAlg::Sha256).to_string())
    }

    /// The port the service listens on, once it has been chosen.
    pub fn port(&self) -> Option<u16> {
        std::fs::read_to_string(self.dir.join("port")).ok()?.trim().parse().ok()
    }

    pub fn set_port(&self, port: u16) -> Result<()> {
        self.write("port", &port.to_string())
    }

    /// Every key that may log in. Read afresh each time, so a line deleted from
    /// the file stops working without a restart.
    pub fn keys(&self) -> Vec<PublicKey> {
        let Ok(text) = std::fs::read_to_string(self.dir.join("authorized_keys")) else {
            return Vec::new();
        };
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| PublicKey::from_openssh(l).ok())
            .collect()
    }

    pub fn allows(&self, key: &PublicKey) -> bool {
        self.keys().iter().any(|k| k.key_data() == key.key_data())
    }

    /// Let `keys` in from now on. `who` becomes the comment on each line.
    pub fn allow(&self, keys: &[PublicKey], who: &str) -> Result<()> {
        let mut text =
            std::fs::read_to_string(self.dir.join("authorized_keys")).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        for key in keys.iter().filter(|k| !self.allows(k)) {
            let mut key = key.clone();
            // The user name came over the wire, and a newline in it would be a
            // second line in this file.
            key.set_comment(who.chars().filter(|c| !c.is_control()).take(80).collect::<String>());
            text.push_str(&key.to_openssh()?);
            text.push('\n');
        }
        self.write("authorized_keys", &text)
    }

    /// Start pairing: a fresh code, replacing any there was.
    pub fn new_code(&self) -> Result<String> {
        let mut raw = [0u8; CODE_LEN];
        rand::fill(&mut raw);
        // 256 is a multiple of 32, so the remainder is uniform.
        let code: String = raw.iter().map(|b| ALPHABET[usize::from(*b) % 32] as char).collect();
        let expires = now() + CODE_LIFETIME.as_secs();
        self.save(&Code { code: code.clone(), expires, tries_left: TRIES })?;
        Ok(format!("{}-{}", &code[..4], &code[4..]))
    }

    /// Whether a code is waiting to be typed. When none is, the server does not
    /// offer password login at all.
    pub fn pairing(&self) -> bool {
        self.code().is_some()
    }

    /// Check a typed code. A wrong one costs a try; a right one is left standing,
    /// for [`Self::close_pairing`] to end once it has done its job.
    pub fn check_code(&self, typed: &str) -> Verdict {
        let Some(mut code) = self.code() else { return Verdict::Wrong };
        let typed: String =
            typed.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_uppercase();
        if same(typed.as_bytes(), code.code.as_bytes()) {
            return Verdict::Right;
        }
        code.tries_left = code.tries_left.saturating_sub(1);
        // A try that could not be counted must not become a free one.
        if code.tries_left == 0 || self.save(&code).is_err() {
            self.close_pairing();
        }
        Verdict::Wrong
    }

    pub fn close_pairing(&self) {
        let _ = std::fs::remove_file(self.dir.join("pairing.json"));
    }

    fn code(&self) -> Option<Code> {
        let text = std::fs::read_to_string(self.dir.join("pairing.json")).ok()?;
        let code: Code = serde_json::from_str(&text).ok()?;
        (code.tries_left > 0 && now() < code.expires).then_some(code)
    }

    fn save(&self, code: &Code) -> Result<()> {
        self.write("pairing.json", &serde_json::to_string(code)?)
    }

    /// Replace a file whole, so a reader never sees half of one.
    fn write(&self, name: &str, text: &str) -> Result<()> {
        let path = self.dir.join(name);
        let temp = self.dir.join(format!("{name}.new"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        {
            use std::io::Write;
            let mut file = options.open(&temp).with_context(|| format!("{}", temp.display()))?;
            file.write_all(text.as_bytes())?;
        }
        std::fs::rename(&temp, &path).with_context(|| format!("write {}", path.display()))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Compare without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("butai-pairing-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Store::at(dir).unwrap()
    }

    fn key() -> PublicKey {
        PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap().public_key().clone()
    }

    #[test]
    fn a_code_is_read_however_it_is_typed() {
        let s = store("typed");
        let code = s.new_code().unwrap();
        assert_eq!(s.check_code(&code), Verdict::Right);
        assert_eq!(s.check_code(&code.to_lowercase().replace('-', " ")), Verdict::Right);
        s.close_pairing();
        assert_eq!(s.check_code(&code), Verdict::Wrong, "a closed code is no code");
    }

    #[test]
    fn five_wrong_guesses_end_the_pairing() {
        let s = store("tries");
        let code = s.new_code().unwrap();
        for _ in 0..TRIES {
            assert!(s.pairing());
            assert_eq!(s.check_code("AAAA-AAAA"), Verdict::Wrong);
        }
        assert!(!s.pairing());
        assert_eq!(s.check_code(&code), Verdict::Wrong, "the right one is too late");
        assert_eq!(s.check_code(""), Verdict::Wrong);
    }

    #[test]
    fn an_old_code_is_refused() {
        let s = store("old");
        s.save(&Code { code: "ABCDEFGH".into(), expires: now() - 1, tries_left: 5 }).unwrap();
        assert!(!s.pairing());
        assert_eq!(s.check_code("ABCDEFGH"), Verdict::Wrong);
    }

    #[test]
    fn a_user_name_cannot_add_a_second_key() {
        let s = store("comment");
        let (mine, other) = (key(), key());
        assert!(!s.allows(&mine));
        s.allow(std::slice::from_ref(&mine), &format!("me\n{}", other.to_openssh().unwrap()))
            .unwrap();
        assert!(s.allows(&mine));
        assert!(!s.allows(&other));
        s.allow(std::slice::from_ref(&mine), "again").unwrap();
        assert_eq!(s.keys().len(), 1, "the same key twice is one line");
    }

    #[test]
    fn the_host_key_stays_the_same() {
        let s = store("host");
        assert_eq!(s.host_fingerprint().unwrap(), s.host_fingerprint().unwrap());
    }
}
