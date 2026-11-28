//! A paired device can identify itself on future hosts started by this user.
//! The Noise credential establishes device identity. Its host-local trust record
//! controls whether a request needs an attended approval.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;
use uuid::Uuid;

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
}

impl Identity {
    pub fn validate(&self) -> Result<(), String> {
        // Names occupy one row; directional overrides could disguise the adjacent IP.
        let hidden_formatting = |c: char| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        };
        if self.name.trim().is_empty()
            || self.name.chars().count() > 100
            || self.name.chars().any(hidden_formatting)
        {
            return Err("Use a computer name up to 100 characters on one line.".into());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct PairedHost {
    pub name: String,
    pub credential: String,
}

// This public prefix selects the *kind* of Noise PSK. Unpaired clients still
// begin with the legacy ephemeral handshake directly. No secret crosses in clear.
pub(super) const SAVED_HELLO: &[u8; 16] = b"Zet saved device";

pub(super) struct Key {
    pub id: Option<Uuid>,
    pub psk: [u8; 32],
}

impl Key {
    pub fn parse(value: &str) -> Result<Self, String> {
        let (id, text) = if let Some(saved) = value.strip_prefix("zet1.") {
            let (id, key) = saved
                .split_once('.')
                .ok_or("Invalid saved device credential.")?;
            (
                Some(Uuid::parse_str(id).map_err(|_| "Invalid saved device credential.")?),
                key,
            )
        } else {
            (None, value)
        };
        let mut psk = [0; 32];
        if text.len() != 43 || URL_SAFE_NO_PAD.decode_slice(text.as_bytes(), &mut psk) != Ok(32) {
            return Err("Enter the complete connection key shown on the host.".into());
        }
        Ok(Self { id, psk })
    }
}

pub(super) struct InstallationKey([u8; 32]);

impl InstallationKey {
    pub fn load(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        #[cfg(windows)]
        let _migration_guard = {
            let lock = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join("pairing-secret.lock"))?;
            lock.lock()?;
            lock
        };
        let path = dir.join("pairing-secret");
        let save = |secret: &[u8; 32]| -> io::Result<NamedTempFile> {
            let mut temp = NamedTempFile::new_in(dir)?;
            #[cfg(windows)]
            temp.write_all(crate::address_book::seal(secret)?.as_bytes())?;
            #[cfg(not(windows))]
            temp.write_all(secret)?;
            temp.as_file().sync_all()?;
            Ok(temp)
        };
        let read = |mut file: File| -> io::Result<Self> {
            let invalid =
                || io::Error::new(io::ErrorKind::InvalidData, "Invalid Zet installation key");
            // Legacy keys are exactly 32 random bytes, including those which
            // happen to start with the textual protected-envelope prefix.
            if file.metadata()?.len() == 32 {
                let mut secret = [0; 32];
                file.read_exact(&mut secret)?;
                #[cfg(unix)]
                crate::address_book::restrict_credentials(&path, &file)?;
                #[cfg(windows)]
                {
                    drop(file);
                    save(&secret)?.persist(&path)?;
                }
                return Ok(Self(secret));
            }
            #[cfg(windows)]
            {
                let mut stored = String::new();
                file.read_to_string(&mut stored)?;
                let secret = crate::address_book::unseal(&stored)?;
                Ok(Self(secret.try_into().map_err(|_| invalid())?))
            }
            #[cfg(not(windows))]
            Err(invalid())
        };
        match File::open(&path) {
            Ok(file) => return read(file),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(io::Error::other)?;
        // A concurrent host must use the winning installation key. The private
        // tempfile is complete before its final name becomes visible.
        match save(&secret)?.persist_noclobber(&path) {
            Ok(_) => Ok(Self(secret)),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                read(File::open(&path)?)
            }
            Err(err) => Err(err.error),
        }
    }

    pub fn psk(&self, pair_id: Uuid) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("fixed HMAC key");
        mac.update(b"Zet saved device PSK v1\0");
        mac.update(pair_id.as_bytes());
        mac.finalize().into_bytes().into()
    }

    pub fn issue(&self, pair_id: Uuid, name: &str) -> PairedHost {
        PairedHost {
            name: name.into(),
            credential: format!(
                "zet1.{pair_id}.{}",
                URL_SAFE_NO_PAD.encode(self.psk(pair_id))
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_hosts_use_the_same_private_installation_key() {
        let dir = tempfile::tempdir().unwrap();
        let pair_id = Uuid::new_v4();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| InstallationKey::load(dir.path()).unwrap().psk(pair_id));
            let second = InstallationKey::load(dir.path()).unwrap().psk(pair_id);
            assert_eq!(first.join().unwrap(), second);
        });
        let path = dir.path().join("pairing-secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
            let previous = fs::read(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let reopened = InstallationKey::load(dir.path()).unwrap();
            assert_eq!(reopened.0.as_slice(), previous);
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::write(&path, b"broken").unwrap();
        assert!(InstallationKey::load(dir.path()).is_err());
        assert_eq!(fs::read(path).unwrap(), b"broken");
    }

    #[cfg(windows)]
    #[test]
    fn windows_migration_preserves_the_original_pairings_and_an_unreadable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pairing-secret");
        let mut original = [7; 32];
        original[..6].copy_from_slice(b"dpapi:");
        fs::write(&path, original).unwrap();
        let id = Uuid::new_v4();
        let expected = InstallationKey(original).psk(id);
        for _ in 0..2 {
            assert_eq!(InstallationKey::load(dir.path()).unwrap().psk(id), expected);
        }
        assert!(fs::read(&path).unwrap().starts_with(b"dpapi:"));
        fs::write(&path, b"dpapi:unreadable envelope").unwrap();
        assert!(InstallationKey::load(dir.path()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"dpapi:unreadable envelope");
    }
}
