//! Both desktop roles share the existing per-user address book.
use crate::direct::{DEFAULT_PORT, FALLBACK_PORT};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct Computer {
    pub(crate) name: String,
    pub(crate) address: SocketAddr,
    /// Issued only after the owner accepts this device. Old address books contain no credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) credential: Option<String>,
}

impl std::fmt::Debug for Computer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Computer")
            .field("name", &self.name)
            .field("address", &self.address)
            .field("paired", &self.credential.is_some())
            .finish()
    }
}

pub(crate) enum Edit {
    List,
    Save(Computer),
    Relocate {
        from: SocketAddr,
        to: SocketAddr,
        credential: String,
    },
    Remove(SocketAddr),
}

/// Only an explicit Connect tries the saved endpoint and the two standard
/// ports of this same IP. Background previews stay at the stored address.
pub(crate) fn saved_endpoints(address: SocketAddr) -> Vec<SocketAddr> {
    let mut endpoints = vec![address];
    for port in [DEFAULT_PORT, FALLBACK_PORT] {
        if address.port() != port {
            let mut alternate = address;
            alternate.set_port(port);
            endpoints.push(alternate);
        }
    }
    endpoints
}

pub(crate) fn pairing_endpoints(value: &str) -> Result<Vec<SocketAddr>, String> {
    let address = endpoint(value)?;
    if value.trim().parse::<SocketAddr>().is_ok() {
        Ok(vec![address])
    } else {
        Ok(saved_endpoints(address))
    }
}

pub(crate) fn endpoint(value: &str) -> Result<SocketAddr, String> {
    let value = value.trim();
    let address = value
        .parse::<SocketAddr>()
        .or_else(|_| {
            let ip = value
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(value);
            ip.parse::<IpAddr>()
                .map(|ip| SocketAddr::new(ip, DEFAULT_PORT))
        })
        .map_err(
            |_| "Enter the computer's IP address. For IPv6 with a port, use [address]:port.",
        )?;
    if address.port() == 0
        || address.ip().is_unspecified()
        || address.ip().is_multicast()
        || matches!(address.ip(), IpAddr::V4(v) if v.is_broadcast())
    {
        return Err("Enter the IP address of a single computer and a port from 1 to 65535.".into());
    }
    Ok(address)
}

pub(crate) fn directory() -> Result<PathBuf, String> {
    if let Some(dir) =
        std::env::var_os("ZET_DATA_DIR").or_else(|| std::env::var_os("NUVION_DATA_DIR"))
    {
        return Ok(PathBuf::from(dir));
    }
    ProjectDirs::from("", "", "Nuvion")
        .map(|p| p.data_local_dir().to_owned())
        .ok_or_else(|| "Could not locate the Zet data directory.".into())
}

#[cfg(windows)]
pub(crate) const PROTECTED: &str = "dpapi:";

#[cfg(windows)]
pub(crate) fn seal(secret: &[u8]) -> io::Result<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    Ok(format!(
        "{PROTECTED}{}",
        STANDARD.encode(dpapi(secret, true)?)
    ))
}

#[cfg(windows)]
pub(crate) fn unseal(stored: &str) -> io::Result<Vec<u8>> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let text = stored
        .strip_prefix(PROTECTED)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid DPAPI envelope"))?;
    let blob = STANDARD
        .decode(text)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    dpapi(&blob, false)
}

#[cfg(windows)]
fn dpapi(data: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).map_err(io::Error::other)?,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // SAFETY: DPAPI only reads the input blob. On success it returns a
    // LocalAlloc buffer that is copied and then released here.
    unsafe {
        let flags = CRYPTPROTECT_UI_FORBIDDEN;
        let ok = if protect {
            CryptProtectData(&input, null(), null(), null(), null(), flags, &mut output)
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                flags,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if output.cbData == 0 || output.pbData.is_null() {
            LocalFree(output.pbData.cast());
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows returned an empty DPAPI result",
            ));
        }
        let result = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(result)
    }
}

#[cfg(unix)]
pub(crate) fn restrict_credentials(path: &Path, file: &File) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let opened = file.metadata()?;
    if opened.mode() & 0o077 != 0 && opened.is_file() && opened.nlink() == 1 {
        // Tighten the opened inode only if the private path still names it
        // directly. Externally linked files retain their owner's permissions.
        let entry = fs::symlink_metadata(path)?;
        if entry.dev() == opened.dev() && entry.ino() == opened.ino() {
            let owner_mode = 0o400 | (opened.mode() & 0o200);
            file.set_permissions(fs::Permissions::from_mode(owner_mode))?;
        }
    }
    Ok(())
}

pub(crate) fn update(dir: &Path, edit: Edit) -> io::Result<Vec<Computer>> {
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("computers.lock"))?;
    lock.lock()?;
    let path = dir.join("computers.json");
    let mut computers: Vec<Computer> = match File::open(&path) {
        Ok(file) => {
            let entries: Vec<Computer> = serde_json::from_reader(BufReader::new(&file))?;
            #[cfg(unix)]
            if entries.iter().any(|pc| pc.credential.is_some()) {
                restrict_credentials(&path, &file)?;
            }
            entries
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    #[cfg(windows)]
    let mut migrate = false;
    #[cfg(not(windows))]
    let migrate = false;
    #[cfg(windows)]
    for credential in computers.iter_mut().filter_map(|pc| pc.credential.as_mut()) {
        if credential.starts_with(PROTECTED) {
            // A book restored from another Windows account may contain keys this
            // user cannot open. Keep that envelope byte-for-byte until re-pairing.
            match unseal(credential)
                .and_then(|bytes| String::from_utf8(bytes).map_err(io::Error::other))
            {
                Ok(plaintext) => *credential = plaintext,
                Err(e) => eprintln!("Zet: could not open a saved computer credential: {e}"),
            }
        } else {
            migrate = true;
        }
    }
    match edit {
        Edit::List if !migrate => return Ok(computers),
        Edit::List => {}
        Edit::Save(pc) => {
            if let Some(previous) = computers
                .iter_mut()
                .find(|entry| entry.address == pc.address)
            {
                *previous = pc;
            } else {
                computers.push(pc);
            }
        }
        Edit::Relocate {
            from,
            to,
            credential,
        } => {
            let Some(index) = computers
                .iter()
                .position(|pc| pc.address == from && pc.credential.as_deref() == Some(&credential))
            else {
                // A concurrent forget or re-pair wins over this older connection.
                return Ok(computers);
            };
            if let Some(existing) = computers.iter().find(|pc| pc.address == to) {
                if existing.credential.as_deref() != Some(&credential) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("The verified address {to} is already saved for another pairing."),
                    ));
                }
                if from == to {
                    return Ok(computers);
                }
                computers.remove(index);
            } else {
                computers[index].address = to;
            }
        }
        Edit::Remove(address) => computers.retain(|entry| entry.address != address),
    }
    #[cfg(windows)]
    let stored = {
        let mut records = computers.clone();
        for credential in records.iter_mut().filter_map(|pc| pc.credential.as_mut()) {
            if !credential.starts_with(PROTECTED) {
                *credential = seal(credential.as_bytes())?;
            }
        }
        records
    };
    #[cfg(not(windows))]
    let stored = &computers;
    let mut file = NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut file, &stored)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(&path)?;
    Ok(computers)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addresses_parse_both_families_and_allow_custom_ports() {
        assert_eq!(endpoint("192.0.2.13").unwrap().port(), 1337);
        assert_eq!(endpoint("192.0.2.13:31337").unwrap().port(), 31337);
        assert_eq!(endpoint("192.0.2.13:47990").unwrap().port(), 47990);
        assert_eq!(
            endpoint("2001:db8::1").unwrap(),
            endpoint("[2001:db8::1]").unwrap()
        );
        assert_eq!(endpoint("[::1]:5555").unwrap().port(), 5555);
        for invalid in [
            "0.0.0.0",
            "224.0.0.1",
            "host.test",
            "[::1]:0",
            "http://192.0.2.1",
        ] {
            assert!(endpoint(invalid).is_err(), "{invalid}");
        }
    }
    #[test]
    fn only_bare_ip_pairing_and_user_selected_saved_computers_get_alternates() {
        for (bare, explicit) in [
            ("192.0.2.5", "192.0.2.5:1337"),
            ("[::1]", "[::1]:1337"),
            ("::1", "[::1]:1337"),
        ] {
            let first = endpoint(explicit).unwrap();
            let mut second = first;
            second.set_port(31337);
            assert_eq!(pairing_endpoints(bare).unwrap(), [first, second]);
            assert_eq!(pairing_endpoints(explicit).unwrap(), [first]);
            assert_eq!(pairing_endpoints(&second.to_string()).unwrap(), [second]);
            assert_eq!(saved_endpoints(second), [second, first]);
            let mut old = first;
            old.set_port(47990);
            assert_eq!(pairing_endpoints(&old.to_string()).unwrap(), [old]);
            assert_eq!(saved_endpoints(old), [old, first, second]);
        }
    }

    #[test]
    fn moving_a_verified_pairing_never_overwrites_another_or_resurrects_forgotten_devices() {
        let dir = tempfile::tempdir().unwrap();
        let old = endpoint("127.0.0.1:47990").unwrap();
        let moved = endpoint("127.0.0.1:1337").unwrap();
        let computer = |address, key: &str| Computer {
            name: "Home".into(),
            address,
            credential: Some(key.into()),
        };
        let relocate = |key: &str| Edit::Relocate {
            from: old,
            to: moved,
            credential: key.into(),
        };
        let write = |edit| update(dir.path(), edit);
        write(Edit::Save(computer(old, "one"))).unwrap();
        write(Edit::Save(computer(moved, "other"))).unwrap();
        assert!(write(relocate("one")).is_err());
        assert_eq!(
            write(Edit::List).unwrap(),
            [computer(old, "one"), computer(moved, "other")]
        );
        write(Edit::Remove(moved)).unwrap();
        assert_eq!(write(relocate("stale")).unwrap(), [computer(old, "one")]);
        assert_eq!(write(relocate("one")).unwrap(), [computer(moved, "one")]);
        assert_eq!(write(relocate("one")).unwrap(), [computer(moved, "one")]);
        write(Edit::Remove(moved)).unwrap();
        assert!(write(relocate("one")).unwrap().is_empty());
    }
    #[test]
    fn simultaneous_edits_persist_without_overwriting_each_other() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for ip in ["192.0.2.1", "192.0.2.2"] {
                let path = dir.path();
                scope.spawn(move || {
                    update(
                        path,
                        Edit::Save(Computer {
                            name: ip.into(),
                            address: endpoint(ip).unwrap(),
                            credential: None,
                        }),
                    )
                    .unwrap()
                });
            }
        });
        let entries = update(dir.path(), Edit::List).unwrap();
        assert_eq!(entries.len(), 2);
        let mut renamed = entries[0].clone();
        renamed.name = "Home".into();
        assert_eq!(
            update(dir.path(), Edit::Save(renamed.clone()))
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            update(dir.path(), Edit::Remove(entries[1].address)).unwrap(),
            vec![renamed]
        );
    }

    #[test]
    fn old_entries_can_be_paired_without_creating_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("computers.json");
        fs::write(&path, r#"[{"name":"Home","address":"127.0.0.1:47990"}]"#).unwrap();
        let mut pc = update(dir.path(), Edit::List).unwrap().pop().unwrap();
        assert!(pc.credential.is_none());
        pc.credential = Some("test-device-credential".into());
        assert!(!format!("{pc:?}").contains("test-device-credential"));
        assert_eq!(
            update(dir.path(), Edit::Save(pc.clone())).unwrap(),
            vec![pc]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn reading_older_credentials_tightens_a_private_file_but_preserves_link_targets() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("computers.json");
        let json = r#"[{"name":"Home","address":"127.0.0.1:1337","credential":"saved"}]"#;
        fs::write(&path, json).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let entries = update(dir.path(), Edit::List).unwrap();
        assert_eq!(entries[0].credential.as_deref(), Some("saved"));
        assert_eq!(fs::read_to_string(&path).unwrap(), json);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);

        let external = dir.path().join("shared.json");
        fs::rename(&path, &external).unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&external, &path).unwrap();
        assert_eq!(update(dir.path(), Edit::List).unwrap(), entries);
        assert_eq!(
            external.metadata().unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[cfg(windows)]
    #[test]
    fn migration_preserves_a_foreign_envelope_and_protects_the_other_cards() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("computers.json");
        let foreign = "dpapi:invalid-foreign-envelope";
        let old = "zet1.test-saved-secret";
        let pc = |port, key: &str| Computer {
            name: "Home".to_owned(),
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            credential: Some(key.to_owned()),
        };
        let records = vec![pc(1337, foreign), pc(31337, old)];
        fs::write(&path, serde_json::to_vec(&records).unwrap()).unwrap();
        assert_eq!(update(dir.path(), Edit::List).unwrap(), records);
        let stored: Vec<Computer> = serde_json::from_reader(File::open(&path).unwrap()).unwrap();
        assert_eq!(stored[0], records[0]);
        let protected = stored[1].credential.as_deref().unwrap();
        assert!(protected.starts_with(PROTECTED));
        assert_eq!(unseal(protected).unwrap(), old.as_bytes());
        assert_eq!(
            update(dir.path(), Edit::Remove(records[0].address)).unwrap(),
            [records[1].clone()]
        );
    }
}
