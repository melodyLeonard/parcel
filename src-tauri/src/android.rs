use anyhow::{ensure, Context};
use std::{
    collections::BTreeMap,
    fs::File,
    os::fd::BorrowedFd,
    path::Path,
    sync::{Arc, Mutex},
};
use tauri::{
    ipc::Channel,
    plugin::{Builder, PluginHandle, TauriPlugin},
    AppHandle, Manager, Wry,
};

struct AndroidFiles(PluginHandle<Wry>);
type Shared = Vec<(File, String)>;
struct PendingShare(Arc<Mutex<Option<anyhow::Result<Shared>>>>);

#[derive(serde::Deserialize)]
struct SharedFile {
    fd: i32,
    name: Vec<u16>,
}

#[derive(serde::Deserialize)]
struct Share {
    error: Option<String>,
    #[serde(default)]
    files: Vec<SharedFile>,
}

fn receive(share: Share) -> anyhow::Result<Shared> {
    if let Some(error) = share.error {
        anyhow::bail!(error);
    }
    ensure!(
        (1..=16).contains(&share.files.len()),
        "Select up to 16 files"
    );
    share
        .files
        .into_iter()
        .map(|item| {
            ensure!(item.fd >= 0, "Invalid shared file");
            // The native channel runs inline. Kotlin keeps every descriptor open until sendObject returns.
            let fd = unsafe { BorrowedFd::borrow_raw(item.fd) };
            let file = File::from(fd.try_clone_to_owned()?);
            let meta = file.metadata()?;
            ensure!(meta.is_file() && meta.len() <= 1 << 40, "Unsupported file");
            Ok((file, String::from_utf16(&item.name)?))
        })
        .collect()
}

pub fn take_shared(app: &AppHandle) -> anyhow::Result<Shared> {
    let pending = app.state::<PendingShare>();
    let Ok(mut ready) = pending.0.try_lock() else {
        return Ok(Vec::new());
    };
    ready.take().unwrap_or_else(|| Ok(Vec::new()))
}

pub fn init() -> TauriPlugin<Wry> {
    Builder::new("parcel-files")
        .setup(|app, api| {
            let handle = api.register_android_plugin("dev.parcel.transfer", "ParcelFilesPlugin")?;
            let pending = Arc::new(Mutex::new(None));
            app.manage(PendingShare(pending.clone()));
            let channel = Channel::<()>::new(move |body| {
                let result = body
                    .deserialize::<Share>()
                    .map_err(anyhow::Error::from)
                    .and_then(receive);
                *pending.lock().unwrap() = Some(result);
                Ok(())
            });
            handle
                .run_mobile_plugin::<()>("watchShares", BTreeMap::from([("channel", channel)]))?;
            app.manage(AndroidFiles(handle));
            Ok(())
        })
        .build()
}

pub fn display_name(app: &AppHandle, uri: &str) -> anyhow::Result<String> {
    let args = BTreeMap::from([("uri", uri)]);
    let AndroidFiles(handle) = app.state::<AndroidFiles>().inner();
    let name: Vec<u16> = handle.run_mobile_plugin("displayName", args)?;
    Ok(String::from_utf16(&name)?)
}

fn invoke<T: serde::de::DeserializeOwned>(
    app: &AppHandle,
    command: &str,
    path: &Path,
) -> anyhow::Result<T> {
    let path = path.to_str().context("Invalid Android file path")?;
    let AndroidFiles(handle) = app.state::<AndroidFiles>().inner();
    Ok(handle.run_mobile_plugin(command, BTreeMap::from([("path", path)]))?)
}

pub fn is_tablet(app: &AppHandle) -> bool {
    let AndroidFiles(handle) = app.state::<AndroidFiles>().inner();
    handle.run_mobile_plugin("isTablet", ()).unwrap_or(false)
}

pub fn name(app: &AppHandle) -> anyhow::Result<String> {
    let AndroidFiles(handle) = app.state::<AndroidFiles>().inner();
    let units: Vec<u16> = handle.run_mobile_plugin("deviceName", ())?;
    Ok(String::from_utf16(&units)?)
}

pub fn publish(app: &AppHandle, path: &Path) -> anyhow::Result<()> {
    invoke(app, "publish", path)
}

pub fn open(app: &AppHandle, path: &Path) -> anyhow::Result<()> {
    invoke(app, "openDownload", path)
}

pub fn share(app: &AppHandle, path: &Path) -> anyhow::Result<()> {
    invoke(app, "shareOriginal", path)
}

pub fn export(app: &AppHandle, path: &Path) -> anyhow::Result<bool> {
    invoke(app, "exportCopy", path)
}

pub fn remove_download(app: &AppHandle, path: &Path) -> anyhow::Result<()> {
    invoke(app, "removeDownload", path)
}

pub fn thumbnail(app: &AppHandle, path: &Path) -> anyhow::Result<Vec<u8>> {
    let filename: String = invoke(app, "thumbnail", path)?;
    ensure!(
        filename.starts_with("parcel-thumb-")
            && filename.ends_with(".png")
            && filename
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.'),
        "Invalid thumbnail name"
    );
    let thumbnail = app.path().app_cache_dir()?.join(filename);
    let data = std::fs::read(&thumbnail);
    let _ = std::fs::remove_file(thumbnail);
    Ok(data?)
}
