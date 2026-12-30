use std::{collections::BTreeMap, fs::File, path::PathBuf, sync::Mutex, time::SystemTime};

use anyhow::{ensure, Result};
use tauri::{ipc::Response, AppHandle, State};

use crate::{message, share::Selection, Device};

#[derive(Clone, PartialEq)]
pub(crate) struct Source {
    path: PathBuf,
    device: u64,
    inode: u64,
    length: u64,
    modified: SystemTime,
}

impl Source {
    pub(crate) fn capture(file: &File, path: PathBuf) -> Option<Self> {
        let meta = file.metadata().ok()?;
        if !path.is_absolute() || !meta.is_file() {
            return None;
        }
        #[cfg(windows)]
        use cap_fs_ext::MetadataExt;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        let identity = cap_std::fs::Metadata::from_file(file).ok()?;
        #[cfg(unix)]
        let identity = &meta;
        Some(Self {
            path,
            device: identity.dev(),
            inode: identity.ino(),
            length: meta.len(),
            modified: meta.modified().ok()?,
        })
    }

    fn verify(&self) -> Result<()> {
        let meta = self.path.symlink_metadata()?;
        ensure!(meta.is_file(), "Preview unavailable");
        #[cfg(unix)]
        let matches = {
            use std::os::unix::fs::MetadataExt;
            self.device == meta.dev()
                && self.inode == meta.ino()
                && self.length == meta.len()
                && self.modified == meta.modified()?
        };
        #[cfg(windows)]
        let matches = {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes() & 0x400 == 0
                && Self::capture(&File::open(&self.path)?, self.path.clone()).as_ref() == Some(self)
        };
        ensure!(matches, "Original file changed");
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Outgoing(Mutex<BTreeMap<u64, Source>>);

impl Outgoing {
    pub(crate) fn remember(&self, ids: &[u64], source: Option<Source>) {
        let Some(source) = source else { return };
        let mut entries = self.0.lock().unwrap();
        for id in ids {
            entries.insert(*id, source.clone());
        }
        while entries.len() > 50 {
            entries.pop_first();
        }
    }
}

async fn render(_app: AppHandle, path: PathBuf, source: Option<Source>) -> Result<Response> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
    let slot = SLOTS.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        if let Some(source) = &source {
            source.verify()?;
        }
        #[cfg(target_vendor = "apple")]
        let bytes = crate::apple::thumbnail(&path)?;
        #[cfg(target_os = "android")]
        let bytes = crate::android::thumbnail(&_app, &path)?;
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        let bytes = crate::desktop::thumbnail(&path)?;
        if let Some(source) = &source {
            source.verify()?;
        }
        Ok(Response::new(bytes))
    })
    .await?
}

#[tauri::command]
pub async fn thumbnail(
    app: AppHandle,
    device: State<'_, Device>,
    id: u64,
) -> Result<Response, String> {
    let transfer = device
        .service
        .transfers()
        .into_iter()
        .find(|t| t.id == id)
        .ok_or("Unknown transfer")?;
    if transfer.incoming {
        let path = device.service.received_path(id).map_err(message)?;
        return render(app, path, None).await.map_err(message);
    }
    let source = device
        .outgoing
        .0
        .lock()
        .unwrap()
        .get(&id)
        .cloned()
        .ok_or("Preview unavailable")?;
    render(app, source.path.clone(), Some(source))
        .await
        .map_err(message)
}

#[tauri::command]
pub async fn selection_thumbnail(
    app: AppHandle,
    selection: State<'_, Mutex<Selection>>,
    token: u64,
) -> Result<Response, String> {
    let source = selection.lock().unwrap().source(token).map_err(message)?;
    let image = render(app, source.path.clone(), Some(source))
        .await
        .map_err(message)?;
    selection.lock().unwrap().source(token).map_err(message)?;
    Ok(image)
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preview_requires_the_same_unmodified_file() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("clip.mov");
        let moved = folder.path().join("other.mov");
        fs::write(&path, b"clip")?;
        let file = File::open(&path)?;
        let source = Source::capture(&file, path.clone()).unwrap();
        source.verify()?;
        fs::rename(&path, &moved)?;
        fs::write(&path, b"clip")?;
        assert!(source.verify().is_err());
        fs::remove_file(&path)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&moved, &path)?;
            assert!(source.verify().is_err());
            fs::remove_file(&path)?;
        }
        fs::rename(&moved, &path)?;
        fs::write(&path, b"modified clip")?;
        assert!(source.verify().is_err());
        Ok(())
    }

    #[test]
    fn group_sends_are_bounded_and_share_the_same_source() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let source = Source::capture(file.as_file(), file.path().to_owned()).unwrap();
        let cache = Outgoing::default();
        for id in 1..50 {
            cache.remember(&[id], Some(source.clone()));
        }
        cache.remember(&[50, 51, 52], Some(source.clone()));
        let entries = cache.0.lock().unwrap();
        assert_eq!(entries.len(), 50);
        assert!(!entries.contains_key(&2));
        for id in 50..=52 {
            assert!(entries.get(&id) == Some(&source));
        }
        Ok(())
    }
}
