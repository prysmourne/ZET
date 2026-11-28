//! Host-local approvals keyed only by the Noise-authenticated device ID.
use super::Identity;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Once, Weak},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::task::{self, JoinHandle};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct TrustedDevice {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone)]
pub(super) struct TrustStore(PathBuf);

impl TrustStore {
    pub fn new(dir: &Path) -> Self {
        Self(dir.join("trusted-devices"))
    }
    fn path(&self, id: Uuid) -> PathBuf {
        self.0.join(id.to_string())
    }
    // Removed approvals also end the pairing. Re-pairing issues a new device ID.
    fn revoked_path(&self, id: Uuid) -> PathBuf {
        self.0
            .with_file_name("revoked-devices")
            .join(id.to_string())
    }

    fn is_revoked(&self, id: Uuid) -> io::Result<bool> {
        match fs::symlink_metadata(self.revoked_path(id)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn read(&self, id: Uuid) -> io::Result<Option<TrustedDevice>> {
        if self.is_revoked(id)? {
            return Ok(None);
        }
        let file = match File::open(self.path(id)) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let record: TrustedDevice = serde_json::from_reader(BufReader::new(file))?;
        if record.id != id
            || (Identity {
                name: record.name.clone(),
            })
            .validate()
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid trusted device record",
            ));
        }
        Ok(Some(record))
    }

    pub(super) fn list(&self) -> io::Result<Vec<TrustedDevice>> {
        let dir = match fs::read_dir(&self.0) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut devices = Vec::new();
        for item in dir {
            let file = item?.file_name();
            // Ignore in-progress tempfiles from another copy of Zet.
            let Some(id) = file.to_str().and_then(|s| Uuid::parse_str(s).ok()) else {
                continue;
            };
            match self.read(id) {
                Ok(Some(record)) => devices.push(record),
                Ok(None) => {}
                // A damaged record cannot authorize a connection. Keep its
                // removal available alongside all other devices in Settings.
                Err(_) => devices.push(TrustedDevice {
                    id,
                    name: "Unreadable approval".into(),
                }),
            }
        }
        devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Ok(devices)
    }

    // Prepare and fsync off the networking and capture threads. Only the final
    // atomic replacement is performed while validating the still-pending card.
    pub fn prepare(&self, device: &TrustedDevice) -> io::Result<NamedTempFile> {
        fs::create_dir_all(&self.0)?;
        let mut file = NamedTempFile::new_in(&self.0)?;
        serde_json::to_writer(&mut file, device)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        Ok(file)
    }
    pub fn commit(&self, device: Uuid, file: NamedTempFile) -> io::Result<()> {
        // A retired credential stays retired, even if a stale approval from
        // another host process arrives after Settings revoked this pairing.
        if self.is_revoked(device)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Pair this device again to issue a new credential.",
            ));
        }
        file.persist(self.path(device))?;
        Ok(())
    }

    pub async fn allows(&self, id: Uuid) -> bool {
        let store = self.clone();
        task::spawn_blocking(move || store.read(id).is_ok_and(|entry| entry.is_some()))
            .await
            .unwrap_or(false)
    }

    pub async fn revoked(&self, id: Uuid) -> bool {
        let store = self.clone();
        task::spawn_blocking(move || store.is_revoked(id).unwrap_or(true))
            .await
            .unwrap_or(true)
    }

    pub async fn name_taken(&self, name: String, device: Option<Uuid>) -> bool {
        let store = self.clone();
        let name = name.trim().to_lowercase();
        task::spawn_blocking(move || {
            store.list().is_ok_and(|devices| {
                devices
                    .iter()
                    .any(|d| Some(d.id) != device && d.name.trim().to_lowercase() == name)
            })
        })
        .await
        .unwrap_or(false)
    }

    pub(super) fn forget(&self, id: Uuid) -> io::Result<()> {
        let revoked = self.revoked_path(id);
        let dir = revoked.parent().expect("revoked device directory");
        fs::create_dir_all(dir)?;
        let marker = NamedTempFile::new_in(dir)?;
        marker.as_file().sync_all()?;
        marker.persist(&revoked)?;
        let removed = remove(&self.path(id));
        let sessions: Vec<_> = ACTIVE
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|s| s.id == id && s.store.0 == self.0)
            .collect();
        for session in sessions {
            session.revoke();
        }
        removed
    }

    pub async fn watch(
        &self,
        id: Uuid,
        trusted: bool,
        stop: impl Fn() + Send + Sync + 'static,
    ) -> Result<Watch, String> {
        let viewer = Arc::new(Viewer {
            store: self.clone(),
            id,
            stop: Box::new(stop),
            revoked: Once::new(),
        });
        {
            let mut active = ACTIVE.lock().unwrap();
            active.retain(|s| s.strong_count() > 0);
            active.push(Arc::downgrade(&viewer));
        }
        // Register first. A concurrent local removal either sees this viewer or
        // the recheck sees the removed file, including during ICE negotiation.
        if !self.permits_session(id, trusted).await {
            viewer.revoke();
            return Err("Trusted access was removed.".into());
        }
        let monitor = task::spawn(async move {
            // Another OS process may remove its approval. This worker reads a
            // single device record; ordinary hosts and frame delivery do no I/O.
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if !viewer.store.permits_session(viewer.id, trusted).await {
                    viewer.revoke();
                    break;
                }
            }
        });
        Ok(Watch { monitor, trusted })
    }

    async fn permits_session(&self, id: Uuid, trusted: bool) -> bool {
        if trusted {
            self.allows(id).await
        } else {
            !self.revoked(id).await
        }
    }
}

pub async fn trusted_devices() -> Result<Vec<TrustedDevice>, String> {
    let store = TrustStore::new(&crate::address_book::directory()?);
    task::spawn_blocking(move || store.list())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Could not load trusted devices: {e}"))
}

pub async fn forget_trusted(id: Uuid) -> Result<Vec<TrustedDevice>, String> {
    let store = TrustStore::new(&crate::address_book::directory()?);
    task::spawn_blocking(move || {
        store.forget(id)?;
        store.list()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("Could not update trusted devices: {e}"))
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

struct Viewer {
    store: TrustStore,
    id: Uuid,
    stop: Box<dyn Fn() + Send + Sync>,
    revoked: Once,
}
impl Viewer {
    fn revoke(&self) {
        self.revoked.call_once(&self.stop);
    }
}
static ACTIVE: Mutex<Vec<Weak<Viewer>>> = Mutex::new(Vec::new());

pub(crate) struct Watch {
    monitor: JoinHandle<()>,
    trusted: bool,
}
impl Watch {
    pub(crate) fn trusted(&self) -> bool {
        self.trusted
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.monitor.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revocation_wins_over_a_prepared_approval_and_stops_an_attended_view() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path());
        let old = TrustedDevice {
            id: Uuid::new_v4(),
            name: "Laptop".into(),
        };
        let prepared = store.prepare(&old).unwrap();
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = stopped.clone();
        let watch = store
            .watch(old.id, false, move || {
                signal.store(true, std::sync::atomic::Ordering::SeqCst)
            })
            .await
            .unwrap();
        assert!(!watch.trusted());
        store.forget(old.id).unwrap();
        assert!(stopped.load(std::sync::atomic::Ordering::SeqCst));
        assert!(store.commit(old.id, prepared).is_err());
        assert!(!store.allows(old.id).await && store.revoked(old.id).await);
        let new = TrustedDevice {
            id: Uuid::new_v4(),
            name: old.name,
        };
        store.commit(new.id, store.prepare(&new).unwrap()).unwrap();
        assert_eq!(store.list().unwrap().as_slice(), std::slice::from_ref(&new));
        assert!(store.allows(new.id).await);
    }

    #[tokio::test]
    async fn a_corrupt_device_cannot_auto_connect_or_hide_unrelated_approvals() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path());
        let good = TrustedDevice {
            id: Uuid::new_v4(),
            name: "My computer".into(),
        };
        store
            .commit(good.id, store.prepare(&good).unwrap())
            .unwrap();
        let broken = Uuid::new_v4();
        fs::write(store.path(broken), "{").unwrap();
        assert!(!store.allows(broken).await);
        assert!(store.allows(good.id).await);
        let visible = store.list().unwrap();
        assert!(visible.contains(&good));
        assert!(visible.iter().any(|v| v.id == broken));
        store.forget(broken).unwrap();
        assert_eq!(store.list().unwrap(), vec![good]);
    }

    #[tokio::test]
    async fn forgetting_a_pairing_keeps_the_retired_id_revoked_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path());
        let device = TrustedDevice {
            id: Uuid::new_v4(),
            name: "Laptop".into(),
        };
        assert!(!store.revoked(device.id).await);
        store
            .commit(device.id, store.prepare(&device).unwrap())
            .unwrap();
        assert!(store.name_taken(" laptop".into(), None).await);
        assert!(!store.name_taken("Laptop".into(), Some(device.id)).await);
        store.forget(device.id).unwrap();
        assert!(store.revoked(device.id).await && !store.allows(device.id).await);
        let restarted = TrustStore::new(dir.path());
        assert!(restarted.revoked(device.id).await);
        assert_eq!(
            restarted
                .commit(device.id, restarted.prepare(&device).unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(restarted.list().unwrap().is_empty());
        assert!(!restarted.allows(device.id).await);
    }
}
