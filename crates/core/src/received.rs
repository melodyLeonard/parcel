use std::{
    collections::VecDeque,
    fs::{self, Metadata},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use crate::{Job, Phase, Service, Transfer};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Stamp {
    File {
        modified: SystemTime,
        size: u64,
        #[cfg(unix)]
        inode: u64,
    },
    Folder {
        created: Option<SystemTime>,
        #[cfg(unix)]
        device: u64,
        #[cfg(unix)]
        inode: u64,
    },
}

impl Stamp {
    pub fn same_file(&self, path: &Path) -> Result<bool> {
        let mut current = Self::read(path)?;
        if let (Self::File { modified, .. }, Self::File { modified: old, .. }) =
            (&mut current, self)
        {
            *modified = *old;
        }
        Ok(*self == current)
    }

    pub fn read(path: &Path) -> Result<Self> {
        let meta: Metadata = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "The received file was replaced");
        Ok(Self::File {
            modified: meta.modified()?,
            size: meta.len(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&meta),
        })
    }

    fn directory(path: &Path) -> Result<Self> {
        Self::directory_metadata(&fs::symlink_metadata(path)?)
    }

    fn directory_metadata(meta: &Metadata) -> Result<Self> {
        ensure!(meta.is_dir(), "The received folder was replaced");
        #[cfg(windows)]
        ensure!(
            std::os::windows::fs::MetadataExt::file_attributes(meta) & 0x400 == 0,
            "The received folder was replaced"
        );
        // Editing a directory's contents changes its length and modification time.
        #[cfg(unix)]
        let created = meta.created().ok();
        #[cfg(not(unix))]
        let created = Some(meta.created()?);
        Ok(Self::Folder {
            created,
            #[cfg(unix)]
            device: std::os::unix::fs::MetadataExt::dev(meta),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(meta),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Archive {
    size: u64,
    bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    #[serde(skip_deserializing)]
    timing: crate::Timing,
    file: String,
    peer: String,
    peer_id: String,
    stamp: Stamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive: Option<Archive>,
    elapsed_ms: Option<u64>,
    #[serde(default)]
    route: String,
    #[serde(default)]
    quic_connections: usize,
    workers: usize,
    #[serde(default)]
    virtual_helpers: usize,
    #[serde(default)]
    digest: Option<[u8; 32]>,
    #[serde(default)]
    helper_bytes: u64,
    #[serde(default)]
    sources: usize,
}

fn stored_route(route: &str) -> &'static str {
    const ROUTES: [&str; 8] = [
        "USB",
        "Direct QUIC (local IP)",
        "Direct QUIC (public IP)",
        "Relay QUIC",
        "LAN TLS",
        "Apple direct TLS",
        "Mixed paths",
        "QUIC",
    ];
    ROUTES.into_iter().find(|&name| name == route).unwrap_or("")
}

pub(super) fn load(
    dir: &Path,
    inbox: &Path,
    previous: &[PathBuf],
) -> Result<(VecDeque<Arc<Job>>, u64)> {
    fs::create_dir_all(dir)?;
    let mut jobs = Vec::new();
    let mut next = 1;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(id) = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&id| id < (1 << 53) - 1)
        else {
            continue;
        };
        next = next.max(id + 1);
        if !path.is_file() || path.metadata()?.len() > 4096 {
            continue;
        }
        let Ok(saved) = serde_json::from_reader::<_, Receipt>(fs::File::open(path)?) else {
            continue;
        };
        if parcel_torrent::validate_name(&saved.file).is_err()
            || saved.peer_id.parse::<iroh::EndpointId>().is_err()
            || !parcel_network::valid_name(&saved.peer)
        {
            continue;
        }
        let (folder, size, bytes) = match (&saved.stamp, &saved.archive) {
            (Stamp::File { size, .. }, None) => (false, *size, *size),
            (Stamp::Folder { .. }, Some(archive))
                if archive.bytes <= archive.size && archive.size <= crate::session::MAX_FILE =>
            {
                (true, archive.size, archive.bytes)
            }
            _ => continue,
        };
        let read = if folder {
            Stamp::directory
        } else {
            Stamp::read
        };
        let Some(path) = std::iter::once(inbox)
            .chain(previous.iter().map(PathBuf::as_path))
            .map(|root| root.join(&saved.file))
            .find(|path| read(path).ok().as_ref() == Some(&saved.stamp))
        else {
            continue;
        };
        let info = Transfer {
            id,
            incoming: true,
            file: saved.file,
            folder,
            peer: saved.peer,
            peer_id: saved.peer_id,
            size,
            bytes,
            pending_bytes: 0,
            resumed_bytes: 0,
            helper_bytes: saved.helper_bytes,
            sources: saved.sources.max(1),
            group_size: 0,
            can_seed: !folder && size >= crate::swarm::MIN_SIZE,
            seeding: false,
            workers: saved.workers,
            virtual_helpers: saved.virtual_helpers,
            apple_trial: 0,
            internet_trial: 0,
            quic_connections: saved.quic_connections,
            route: stored_route(&saved.route),
            relay: None,
            quic_path: None,
            can_pause: false,
            paused_by_peer: false,
            phase: Phase::Complete,
            error: None,
            saved_as: Some(path),
            elapsed_ms: saved.elapsed_ms,
        };
        jobs.push(Arc::new(Job {
            timing: Default::default(),
            in_flight: Default::default(),
            info: Mutex::new(info),
            control: Default::default(),
            stop: CancellationToken::new(),
            answer: Mutex::new(None),
            started: Default::default(),
            stamp: Mutex::new(Some(saved.stamp)),
            digest: saved
                .digest
                .map(std::sync::OnceLock::from)
                .unwrap_or_default(),
        }));
    }
    jobs.sort_by_cached_key(|j| std::cmp::Reverse(j.info.lock().id));
    Ok((jobs.into(), next))
}

#[cfg(target_vendor = "apple")]
pub(super) struct FolderDelete {
    id: u64,
    token: String,
    issued: std::time::Instant,
    modified: SystemTime,
}

#[cfg(target_vendor = "apple")]
impl Service {
    pub fn prepare_folder_delete(&self, id: u64) -> Result<String> {
        let path = self.received_folder(id)?;
        let token = format!("{:032x}", rand::random::<u128>());
        let request = FolderDelete {
            id,
            token: token.clone(),
            issued: std::time::Instant::now(),
            modified: fs::symlink_metadata(path)?.modified()?,
        };
        *self.0.pending_delete.lock() = Some(request);
        Ok(token)
    }

    fn take_folder_delete(&self, id: u64, token: &str) -> Option<FolderDelete> {
        self.0
            .pending_delete
            .lock()
            .take_if(|r| r.id == id && r.token == token)
    }

    pub fn cancel_folder_delete(&self, id: u64, token: &str) {
        self.take_folder_delete(id, token);
    }

    pub fn delete_folder(&self, id: u64, token: &str) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        let request = self
            .take_folder_delete(id, token)
            .filter(|r| r.issued.elapsed().as_secs() < 120)
            .context("Confirm folder deletion again.")?;
        let path = self.received_folder(id)?;
        let job = self.job(id)?;
        let handle = fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .context("Folder unavailable")?;
        let metadata = handle.metadata()?;
        ensure!(
            job.stamp.lock().as_ref() == Some(&Stamp::directory_metadata(&metadata)?)
                && metadata.modified()? == request.modified,
            "The folder changed. Review its contents before deleting it."
        );
        cap_std::fs::Dir::from_std_file(handle)
            .remove_open_dir_all()
            .context("Couldn’t delete the entire folder. Review the remaining items in Files.")?;
        self.0
            .history
            .lock()
            .retain(|item| !Arc::ptr_eq(item, &job));
        let _ = fs::remove_file(self.0.receipts.join(id.to_string()));
        Ok(())
    }
}

impl Service {
    pub(super) fn remember(&self, job: &Job, path: PathBuf) -> Result<()> {
        let mut info = job.info.lock();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("Invalid filename")?;
        let stamp = if info.folder {
            parcel_torrent::validate_name(name)?;
            Stamp::directory(&path)?
        } else {
            Stamp::read(&path)?
        };
        info.file = name.to_owned();
        info.saved_as = Some(path);
        info.can_seed = !info.folder && info.size >= crate::swarm::MIN_SIZE;
        *job.stamp.lock() = Some(stamp.clone());
        info.elapsed_ms = info.elapsed_ms.or_else(|| job.elapsed_ms());
        let saved = Receipt {
            timing: *job.timing.lock(),
            route: info.route.into(),
            quic_connections: info.quic_connections,
            file: info.file.clone(),
            peer: info.peer.clone(),
            peer_id: info.peer_id.clone(),
            stamp,
            archive: info.folder.then_some(Archive {
                size: info.size,
                bytes: info.bytes,
            }),
            elapsed_ms: info.elapsed_ms,
            workers: info.workers,
            virtual_helpers: info.virtual_helpers,
            digest: job.digest.get().copied(),
            helper_bytes: info.helper_bytes,
            sources: info.sources,
        };
        let id = info.id;
        drop(info);
        let mut tmp = NamedTempFile::new_in(&self.0.receipts)?;
        serde_json::to_writer(&mut tmp, &saved)?;
        tmp.persist_noclobber(self.0.receipts.join(id.to_string()))?;
        Ok(())
    }

    pub fn received_path(&self, id: u64) -> Result<PathBuf> {
        let job = self.job(id)?;
        let info = job.info.lock();
        ensure!(
            info.incoming && info.phase == Phase::Complete,
            "File has not been received"
        );
        ensure!(!info.folder, "Open this folder to choose a file");
        let path = info.saved_as.clone().context("File unavailable")?;
        ensure!(
            job.stamp.lock().as_ref() == Some(&Stamp::read(&path)?),
            "File changed since delivery"
        );
        Ok(path)
    }

    pub fn received_folder(&self, id: u64) -> Result<PathBuf> {
        let job = self.job(id)?;
        let info = job.info.lock();
        ensure!(
            info.incoming && info.folder && info.phase == Phase::Complete,
            "Folder has not been received"
        );
        let path = info.saved_as.clone().context("Folder unavailable")?;
        ensure!(
            job.stamp.lock().as_ref() == Some(&Stamp::directory(&path)?),
            "The received folder was replaced"
        );
        Ok(path)
    }

    pub async fn save_received(&self, id: u64, target: PathBuf, moving: bool) -> Result<()> {
        let source = self.received_path(id)?;
        ensure!(
            source != target && !target.try_exists()?,
            "Choose a different name or folder. A file already exists there."
        );
        let job = self.job(id)?;
        let expected = job.digest.get().copied();
        let stamp = job.stamp.lock().clone().context("File unavailable")?;
        let Stamp::File { size, .. } = stamp else {
            anyhow::bail!("Open this folder to choose a file");
        };
        let staged = tokio::task::spawn_blocking(move || {
            ensure!(
                Stamp::read(&source)? == stamp,
                "The original file has changed"
            );
            let mut src = fs::File::open(&source)?;
            let output = target.parent().context("Select a destination folder")?;
            let mut tmp = NamedTempFile::new_in(output)?;
            ensure!(
                std::io::copy(&mut src, &mut tmp)? == size,
                "Incomplete copy"
            );
            tmp.as_file().sync_all()?;
            ensure!(
                Stamp::read(&source)? == stamp,
                "The file changed while copying"
            );
            anyhow::Ok((tmp, target))
        })
        .await??;
        let (tmp, target) = staged;
        if let Some(digest) = expected {
            parcel_torrent::verify(Arc::new(tmp.reopen()?), digest).await?;
        } else {
            ensure!(!moving, "Use Save a copy for this older file");
        }
        tokio::task::spawn_blocking(move || tmp.persist_noclobber(target)).await??;
        if moving {
            self.delete_received(id)
                .context("Copy saved, original retained in Parcel")?;
        }
        Ok(())
    }

    pub fn delete_received(&self, id: u64) -> Result<()> {
        let mut history = self.0.history.lock();
        let index = history
            .iter()
            .position(|job| job.info.lock().id == id)
            .context("Transfer no longer available")?;
        {
            let job = &history[index];
            let info = job.info.lock();
            ensure!(
                info.incoming && info.phase == Phase::Complete,
                "Only received files can be deleted"
            );
            ensure!(!info.folder, "Confirm folder deletion first.");
            let path = info.saved_as.as_deref().context("File unavailable")?;
            let current = Stamp::read(path).context("File unavailable")?;
            ensure!(
                job.stamp.lock().as_ref() == Some(&current),
                "File has changed. Review it in your files."
            );
            fs::remove_file(path)?;
            self.stop_seed(id);
        }
        history.remove(index);
        let _ = fs::remove_file(self.0.receipts.join(id.to_string()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parcel_network::Network;

    #[cfg(target_vendor = "apple")]
    #[tokio::test]
    async fn delete_only_the_confirmed_received_folder() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let state = root.path().join("state");
        let inbox = root.path().join("inbox");
        let net = Network::loopback(&state, "Tablet").await?;
        let app = Service::from_network(&state, Some(&inbox), &[], net).await?;
        let new_folder = |name: &str| -> Result<u64> {
            let path = inbox.join(name);
            fs::create_dir_all(path.join("Subtitles"))?;
            fs::write(path.join("Subtitles/en.srt"), b"hello")?;
            let job = app.track(
                app.network().id(),
                "Mac".into(),
                format!("{name}.zip"),
                5,
                Some(tokio::sync::oneshot::channel().0),
                crate::Payload::Folder,
            );
            let id = job.snapshot().id;
            assert!(app.prepare_folder_delete(id).is_err());
            job.info.lock().bytes = 5;
            app.remember(&job, path)?;
            job.finish(Ok(Phase::Complete));
            Ok(id)
        };
        let id = new_folder("Film")?;
        let other = new_folder("Film (1)")?;
        let path = app.received_folder(id)?;
        let keep = app.received_folder(other)?;
        symlink(&keep, path.join("external"))?;
        let outgoing = app.track(
            app.network().id(),
            "Mac".into(),
            "Film.zip".into(),
            5,
            None,
            crate::Payload::Folder,
        );
        outgoing.finish(Ok(Phase::Complete));
        assert!(app.prepare_folder_delete(outgoing.snapshot().id).is_err());
        assert!(app.delete_received(id).is_err());
        assert!(app.delete_folder(id, "").is_err());
        let cancelled = app.prepare_folder_delete(id)?;
        app.cancel_folder_delete(id, &cancelled);
        assert!(app.delete_folder(id, &cancelled).is_err());
        let expired = app.prepare_folder_delete(id)?;
        app.0.pending_delete.lock().as_mut().unwrap().issued -= std::time::Duration::from_secs(121);
        assert!(app.delete_folder(id, &expired).is_err());
        let changed = app.prepare_folder_delete(id)?;
        fs::File::open(&path)?
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(2))?;
        assert!(app.delete_folder(id, &changed).is_err());
        let stale = app.prepare_folder_delete(id)?;
        let token = app.prepare_folder_delete(id)?;
        assert!(app.delete_folder(id, &stale).is_err());
        assert!(app.delete_folder(other, &token).is_err());
        assert_eq!(fs::read(path.join("Subtitles/en.srt"))?, b"hello");
        app.delete_folder(id, &token)?;
        assert!(!path.exists() && app.job(id).is_err());
        assert!(app.delete_folder(id, &token).is_err());
        assert_eq!(fs::read(keep.join("Subtitles/en.srt"))?, b"hello");
        let receipts = state.join("received");
        assert!(!receipts.join(id.to_string()).exists());
        let (history, _) = load(&receipts, &inbox, &[])?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].snapshot().id, other);
        let token = app.prepare_folder_delete(other)?;
        fs::rename(&keep, &path)?;
        symlink(&path, &keep)?;
        assert!(app.delete_folder(other, &token).is_err());
        assert_eq!(fs::read(path.join("Subtitles/en.srt"))?, b"hello");
        assert!(receipts.join(other.to_string()).is_file());
        app.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn folder_receipt_tracks_the_directory_and_retains_archive_progress() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path().join("state");
        let inbox = root.path().join("inbox");
        let open = || async {
            let net = Network::loopback(&state, "Tablet").await?;
            Service::from_network(&state, Some(&inbox), &[], net).await
        };
        let app = open().await?;
        let path = inbox.join("Project (2)");
        fs::create_dir(&path)?;
        let size = crate::swarm::MIN_SIZE + 11;
        let job = app.track(
            app.network().id(),
            "Mac".into(),
            "Project.zip".into(),
            size,
            Some(tokio::sync::oneshot::channel().0),
            crate::Payload::Folder,
        );
        let id = {
            let mut info = job.info.lock();
            info.phase = Phase::Extracting;
            info.bytes = size;
            info.elapsed_ms = Some(982);
            info.id
        };
        app.remember(&job, path.clone())?;
        assert!(app.received_folder(id).is_err());
        job.finish(Ok(Phase::Complete));
        assert_eq!(app.received_folder(id)?, path);
        assert!(!job.snapshot().can_seed);
        app.close().await;

        fs::write(path.join("notes.txt"), b"edited")?;
        let app = open().await?;
        let item = app.job(id)?.snapshot();
        assert!(item.folder && !item.can_seed && !item.seeding);
        assert_eq!(item.file, "Project (2)");
        assert_eq!(
            (item.size, item.bytes, item.elapsed_ms),
            (size, size, Some(982))
        );
        assert_eq!(app.received_folder(id)?, path);
        assert!(app.received_path(id).is_err());
        assert!(app.delete_received(id).is_err());
        assert!(app.set_seeding(id, true).is_err());
        assert!(
            app.save_received(id, inbox.join("moved"), true)
                .await
                .is_err()
        );
        assert_eq!(fs::read(path.join("notes.txt"))?, b"edited");

        let original = inbox.join("old");
        fs::rename(&path, &original)?;
        fs::create_dir(&path)?;
        assert!(app.received_folder(id).is_err());
        assert!(load(&state.join("received"), &inbox, &[])?.0.is_empty());
        #[cfg(unix)]
        {
            fs::remove_dir(&path)?;
            std::os::unix::fs::symlink(&original, &path)?;
            assert!(app.received_folder(id).is_err());
            assert!(load(&state.join("received"), &inbox, &[])?.0.is_empty());
        }
        app.close().await;
        Ok(())
    }
}
