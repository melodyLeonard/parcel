use std::{fs::File, path::PathBuf, sync::Mutex};

#[cfg(target_os = "macos")]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

#[cfg(not(target_os = "android"))]
use anyhow::Context;
use anyhow::{ensure, Result};
#[cfg(any(target_os = "macos", target_os = "android"))]
use parcel_core::Phase;
use serde::Serialize;
#[cfg(not(target_os = "android"))]
use std::path::Path;
#[cfg(any(target_vendor = "apple", target_os = "android"))]
use std::time::Duration;
#[cfg(any(target_os = "macos", target_os = "android"))]
use tauri::Manager;
#[cfg(target_os = "macos")]
use tauri::Url;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;
#[cfg(target_os = "ios")]
use tauri_plugin_fs::{FilePath, FsExt};

use crate::{message, previews::Source, Device};

#[derive(Default)]
pub struct Selection {
    version: u64,
    items: Vec<Item>,
    error: Option<String>,
    #[cfg(target_os = "ios")]
    scope: Option<Scope>,
    #[cfg(target_os = "ios")]
    folder_access: Option<std::sync::Arc<dyn Send + Sync>>,
}

struct Item {
    name: String,
    file: File,
    size: u64,
    folder: Option<PathBuf>,
    source: Option<Source>,
}

#[derive(Serialize)]
pub struct Preview {
    token: u64,
    names: Vec<String>,
    folders: usize,
    size: u64,
    error: Option<String>,
}

impl Selection {
    pub(crate) fn source(&self, token: u64) -> Result<Source> {
        ensure!(self.version == token, "Selection changed");
        let [item] = self.items.as_slice() else {
            anyhow::bail!("Select one file");
        };
        item.source
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Preview unavailable"))
    }

    pub fn preview(&self) -> Option<Preview> {
        if self.items.is_empty() && self.error.is_none() {
            return None;
        }
        Some(Preview {
            token: self.version,
            names: self.items.iter().map(|f| f.name.clone()).collect(),
            folders: self
                .items
                .iter()
                .filter(|item| item.folder.is_some())
                .count(),
            size: self.items.iter().map(|f| f.size).sum(),
            error: self.error.clone(),
        })
    }

    fn stage(&mut self, version: u64, item: Item) -> Result<()> {
        ensure!(
            version == self.version && self.items.is_empty(),
            "Another item is already selected"
        );
        self.version += 1;
        self.error = None;
        self.items.push(item);
        Ok(())
    }

    fn take(&mut self, token: u64) -> Result<Vec<Item>> {
        ensure!(
            self.version == token,
            "Selection changed. Choose a device again."
        );
        self.error = None;
        #[cfg(target_os = "ios")]
        {
            self.scope.take();
            self.folder_access.take();
        }
        self.version += 1;
        Ok(std::mem::take(&mut self.items))
    }
}

#[cfg(target_os = "android")]
pub fn receive(app: &AppHandle) {
    let files = crate::android::take_shared(app);
    if matches!(&files, Ok(items) if items.is_empty()) {
        return;
    }
    let selection = app.state::<Mutex<Selection>>();
    let mut current = selection.lock().unwrap();
    current.version += 1;
    current.items.clear();
    current.error = None;
    let items = files.and_then(|files| {
        files
            .into_iter()
            .map(|(file, name)| {
                let size = file.metadata()?.len();
                Ok(Item {
                    file,
                    name,
                    size,
                    folder: None,
                    source: None,
                })
            })
            .collect()
    });
    match items {
        Ok(items) => current.items = items,
        Err(error) => current.error = Some(error.to_string()),
    }
}

#[cfg(target_os = "macos")]
fn open_selected(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)?;
    Ok(file)
}

#[cfg(not(target_os = "android"))]
fn check_folder(path: &Path, original: &File) -> Result<()> {
    use cap_fs_ext::MetadataExt;
    #[cfg(target_os = "macos")]
    let file = open_selected(path)?;
    #[cfg(not(target_os = "macos"))]
    let file = crate::folders::open_root(path)?.into_std_file();
    let expected = cap_std::fs::Metadata::from_file(original)?;
    let current = cap_std::fs::Metadata::from_file(&file)?;
    ensure!(
        current.is_dir() && current.dev() == expected.dev() && current.ino() == expected.ino(),
        "The selected folder changed. Share it again."
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn load(urls: Vec<Url>) -> Result<Vec<Item>> {
    ensure!((1..=16).contains(&urls.len()), "Select up to 16 items");
    urls.into_iter()
        .map(|url| {
            ensure!(
                url.scheme() == "file" && matches!(url.host_str(), None | Some("localhost")),
                "Choose a local file or folder"
            );
            let path = url.to_file_path().ok().context("Unsupported item")?;
            local_item(path)
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn local_item(path: PathBuf) -> Result<Item> {
    // macOS aliases these system directories even for ordinary temporary files.
    let mut path: PathBuf = path.components().collect();
    if (path.starts_with("/var") || path.starts_with("/tmp"))
        && path.parent() != Some(Path::new("/"))
    {
        path = Path::new("/private").join(path.strip_prefix("/")?);
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid filename")?
        .to_owned();
    let before = path.symlink_metadata()?;
    ensure!(
        before.is_file() || before.is_dir(),
        "Select an original file or folder"
    );
    let file = open_selected(&path)?;
    let meta = file.metadata()?;
    ensure!(
        before.dev() == meta.dev() && before.ino() == meta.ino(),
        "Selection changed"
    );
    ensure!(
        meta.is_dir() || (meta.is_file() && meta.len() <= 1 << 40),
        "Unsupported item"
    );
    Ok(Item {
        source: Source::capture(&file, path.clone()),
        name,
        file,
        size: if meta.is_dir() { 0 } else { meta.len() },
        folder: meta.is_dir().then_some(path),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "android")))]
fn local_item(path: PathBuf) -> Result<Item> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid filename")?
        .to_owned();
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() || meta.is_dir(),
        "Select an original file or folder"
    );
    let file = if meta.is_dir() {
        crate::folders::open_root(&path)?.into_std_file()
    } else {
        File::open(&path)?
    };
    Ok(Item {
        source: Source::capture(&file, path.clone()),
        file,
        name,
        size: if meta.is_dir() { 0 } else { meta.len() },
        folder: meta.is_dir().then_some(path),
    })
}

#[cfg(target_os = "macos")]
pub fn opened(app: &AppHandle, urls: Vec<Url>) {
    if urls.is_empty() {
        return;
    }
    let selection = app.state::<Mutex<Selection>>();
    let mut current = selection.lock().unwrap();
    current.version += 1;
    let version = current.version;
    current.items.clear();
    current.error = None;
    drop(current);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let items = load(urls);
        let selection = app.state::<Mutex<Selection>>();
        let mut current = selection.lock().unwrap();
        if current.version == version {
            match items {
                Ok(items) => current.items = items,
                Err(e) => current.error = Some(e.to_string()),
            }
        }
    });
}

#[cfg(target_os = "ios")]
pub struct Scope(AppHandle, FilePath);

#[cfg(target_os = "ios")]
impl Scope {
    pub fn new(app: &AppHandle, path: &FilePath) -> Option<Self> {
        matches!(path, FilePath::Url(_)).then(|| Self(app.clone(), path.clone()))
    }

    pub fn until_done(self, service: &parcel_core::Service, ids: Vec<u64>) {
        let service = service.clone();
        tauri::async_runtime::spawn(async move {
            while service
                .transfers()
                .iter()
                .any(|t| ids.contains(&t.id) && !t.phase.finished())
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            drop(self);
        });
    }
}

#[cfg(target_os = "ios")]
impl Drop for Scope {
    fn drop(&mut self) {
        let _ = self
            .0
            .fs()
            .stop_accessing_security_scoped_resource(self.1.clone());
    }
}

#[cfg(desktop)]
#[tauri::command]
pub async fn stage_drop(
    device: State<'_, Device>,
    selection: State<'_, Mutex<Selection>>,
) -> Result<bool, String> {
    let path = crate::take_drop(&device.dropped)?;
    let version = selection.lock().unwrap().version;
    let item = tokio::task::spawn_blocking(move || local_item(path))
        .await
        .map_err(message)?
        .map_err(message)?;
    selection
        .lock()
        .unwrap()
        .stage(version, item)
        .map_err(message)?;
    Ok(true)
}

#[tauri::command]
pub async fn pick_for_group(
    app: AppHandle,
    selection: State<'_, Mutex<Selection>>,
    folder: bool,
) -> Result<bool, String> {
    let version = selection.lock().unwrap().version;
    if folder {
        #[cfg(target_os = "android")]
        return Err("Select a ZIP file".into());
        #[cfg(not(target_os = "android"))]
        {
            #[cfg(target_os = "ios")]
            let Some(access) = crate::apple::directory(app, true).await.map_err(message)?
            else {
                return Ok(false);
            };
            #[cfg(target_os = "ios")]
            let path = access.path.clone();
            #[cfg(desktop)]
            let Some(path) = crate::actions::directory(app).await.map_err(message)?
            else {
                return Ok(false);
            };
            let item = local_item(path).map_err(message)?;
            if item.folder.is_none() {
                return Err("Choose a folder".into());
            }
            let mut current = selection.lock().unwrap();
            current.stage(version, item).map_err(message)?;
            #[cfg(target_os = "ios")]
            {
                current.folder_access = Some(std::sync::Arc::new(access));
            }
            return Ok(true);
        }
    }
    let dialog = app.dialog().file().set_title("Choose a file to send");
    let Some(path) = tokio::task::spawn_blocking(move || dialog.blocking_pick_file())
        .await
        .map_err(message)?
    else {
        return Ok(false);
    };
    #[cfg(target_os = "ios")]
    let scope = Scope::new(&app, &path);
    #[cfg(desktop)]
    let item = local_item(path.into_path().map_err(message)?).map_err(message)?;
    #[cfg(mobile)]
    let item = {
        let (file, name) = crate::read_file(&app, &path).map_err(message)?;
        let meta = file.metadata().map_err(message)?;
        if !meta.is_file() {
            return Err("Select a regular file".into());
        }
        Item {
            name,
            source: path
                .into_path()
                .ok()
                .and_then(|p| Source::capture(&file, p)),
            file,
            size: meta.len(),
            folder: None,
        }
    };
    let mut current = selection.lock().unwrap();
    current.stage(version, item).map_err(message)?;
    #[cfg(target_os = "ios")]
    {
        current.scope = scope;
    }
    Ok(true)
}

#[tauri::command]
pub fn clear_selection(selection: State<'_, Mutex<Selection>>, token: u64) -> Result<(), String> {
    selection
        .lock()
        .unwrap()
        .take(token)
        .map(|_| ())
        .map_err(message)
}

#[tauri::command]
pub async fn send_selection(
    selection: State<'_, Mutex<Selection>>,
    device: State<'_, Device>,
    token: u64,
    peers: Vec<String>,
) -> Result<(), String> {
    let folder = {
        let mut current = selection.lock().unwrap();
        let [item] = current.items.as_slice() else {
            return Err("Select one file or folder".into());
        };
        if current.version != token {
            return Err("Selection changed. Choose an item again.".into());
        }
        let file = item.file.try_clone().map_err(message)?;
        if let Some(path) = &item.folder {
            #[cfg(target_os = "ios")]
            let access = current.folder_access.clone();
            #[cfg(not(target_os = "ios"))]
            let access = ();
            (path.clone(), file, access)
        } else {
            if file.metadata().map_err(message)?.len() != item.size {
                return Err("The file changed. Choose it again.".into());
            }
            let ids = device
                .service
                .send_many(&peers, file, item.name.clone())
                .map_err(message)?;
            device.outgoing.remember(&ids, item.source.clone());
            #[cfg(target_os = "ios")]
            if let Some(scope) = current.scope.take() {
                scope.until_done(&device.service, ids);
            }
            current.take(token).map_err(message)?;
            return Ok(());
        }
    };
    #[cfg(not(target_os = "android"))]
    {
        let (path, original, _access) = folder;
        let first = peers.first().ok_or("Choose a device")?;
        if peers.len() > parcel_core::MAX_RECIPIENTS {
            return Err("Too many devices selected".into());
        }
        let devices = device.service.network().peers();
        for (index, peer) in peers.iter().enumerate() {
            if peers[..index].contains(peer) {
                return Err("Choose each device only once".into());
            }
            if !devices.iter().any(|d| &d.id == peer) {
                return Err("Device no longer available".into());
            }
        }
        check_folder(&path, &original).map_err(message)?;
        for peer in &peers {
            device.service.warm_peer(peer);
        }
        let (archive, name) = crate::actions::prepare_folder(&device, first, path.clone())
            .await
            .map_err(message)?;
        check_folder(&path, &original).map_err(message)?;
        let mut current = selection.lock().unwrap();
        if current.version != token {
            return Err("Selection changed. Choose a folder again.".into());
        }
        device
            .service
            .send_folder_many(&peers, archive, name)
            .map_err(message)?;
        current.take(token).map_err(message)?;
        Ok(())
    }
    #[cfg(target_os = "android")]
    {
        let _ = folder;
        Err("Select a ZIP file".into())
    }
}

#[cfg(any(target_os = "macos", target_os = "android"))]
#[tauri::command]
pub async fn share_selection(
    selection: State<'_, Mutex<Selection>>,
    device: State<'_, Device>,
    token: u64,
    peer: Option<String>,
) -> Result<(), String> {
    let items = selection.lock().unwrap().take(token).map_err(message)?;
    let Some(peer) = peer else { return Ok(()) };
    let service = device.service.clone();
    service.warm_peer(&peer);
    let count = items.len();
    for (i, item) in items.into_iter().enumerate() {
        let folder = item.folder.is_some();
        #[cfg(target_os = "macos")]
        let (file, name) = if let Some(path) = item.folder {
            check_folder(&path, &item.file).map_err(message)?;
            let archive = crate::actions::prepare_folder(&device, &peer, path.clone())
                .await
                .map_err(message)?;
            check_folder(&path, &item.file).map_err(message)?;
            archive
        } else {
            (item.file, item.name)
        };
        #[cfg(target_os = "android")]
        let (file, name) = (item.file, item.name);
        let id = if folder {
            service.send_folder(&peer, file, name)
        } else {
            service.send(&peer, file, name)
        }
        .map_err(message)?;
        device.outgoing.remember(&[id], item.source);
        if i + 1 < count {
            loop {
                let t = service
                    .transfers()
                    .into_iter()
                    .find(|t| t.id == id)
                    .ok_or("Transfer ended")?;
                if t.phase == Phase::Complete {
                    break;
                }
                if t.phase.finished() {
                    return Err("Remaining items were not sent".into());
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    use tempfile::tempdir;

    #[test]
    fn selection_requires_the_current_version() {
        let mut selection = Selection::default();
        assert!(selection.take(1).is_err());
        assert!(selection.take(0).is_ok());
        assert!(selection.take(0).is_err());
        assert!(load(vec![Url::parse("https://example.com").unwrap()]).is_err());
    }

    #[test]
    fn staging_consumes_only_fresh_single_drops_and_rejects_stale_pickers() -> Result<()> {
        use std::time::Instant;
        let temp = tempdir()?;
        let path = temp.path().join("Movie");
        fs::create_dir(&path)?;
        let note = path.join("notes.txt");
        fs::write(&note, b"Test")?;
        let drop = Mutex::new(Some((Instant::now(), path.clone())));
        let mut selection = Selection::default();
        let item = local_item(crate::take_drop(&drop).unwrap())?;
        assert!(crate::take_drop(&drop).is_err());
        selection.stage(0, item)?;
        let preview = selection.preview().unwrap();
        assert_eq!(preview.folders, 1);
        assert!(selection.source(preview.token).is_err());
        assert_eq!(preview.names, ["Movie"]);
        assert!(selection.stage(0, local_item(note.clone())?).is_err());
        selection.take(preview.token)?;
        assert!(selection
            .stage(preview.token, local_item(note.clone())?)
            .is_err());
        selection.stage(selection.version, local_item(note)?)?;
        let file = selection.preview().unwrap();
        assert_eq!(file.folders, 0);
        assert_eq!(file.size, 4);
        assert!(selection.source(preview.token).is_err());
        selection.source(file.token)?;
        selection.take(file.token)?;
        assert!(selection.source(file.token).is_err());
        assert!(selection.take(preview.token).is_err());
        *drop.lock().unwrap() = Some((Instant::now() - Duration::from_secs(5), path));
        assert!(crate::take_drop(&drop).is_err());
        assert!(drop.lock().unwrap().is_none());
        Ok(())
    }

    #[test]
    fn mixed_selection_keeps_folders_unpacked_until_sent() -> Result<()> {
        let temp = tempdir()?;
        let folder = temp.path().join("Trip 夏");
        let note = temp.path().join("note.txt");
        fs::create_dir(&folder)?;
        fs::write(&note, b"hello")?;
        let mut selection = Selection {
            items: load(vec![
                Url::from_directory_path(&folder).unwrap(),
                Url::from_file_path(&note).unwrap(),
            ])?,
            ..Selection::default()
        };
        let preview = selection.preview().unwrap();
        assert_eq!(preview.names, ["Trip 夏", "note.txt"]);
        assert_eq!(preview.folders, 1);
        assert!(selection.source(preview.token).is_err());
        assert_eq!(preview.size, 5);
        assert!(selection.items[0].file.metadata()?.is_dir());
        assert!(selection.items[1].file.metadata()?.is_file());
        drop(selection.take(preview.token)?);
        assert!(selection.preview().is_none());
        assert!(selection.take(preview.token).is_err());
        assert_eq!(fs::read_dir(temp.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn links_and_replaced_folders_are_rejected() -> Result<()> {
        let temp = tempdir()?;
        let folder = temp.path().join("Original");
        let link = temp.path().join("Link");
        fs::create_dir_all(folder.join("Nested"))?;
        symlink(&folder, &link)?;
        for path in [&link, &link.join("Nested")] {
            assert!(load(vec![Url::from_directory_path(path).unwrap()]).is_err());
        }
        let items = load(vec![Url::from_directory_path(&folder).unwrap()])?;
        let item = &items[0];
        let path = item.folder.as_ref().unwrap();
        check_folder(path, &item.file)?;
        fs::rename(&folder, temp.path().join("Moved"))?;
        fs::create_dir(&folder)?;
        assert!(check_folder(path, &item.file).is_err());
        Ok(())
    }
}
