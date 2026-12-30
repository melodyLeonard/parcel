use super::{message, Device};
#[cfg(not(target_os = "android"))]
use anyhow::Context;
use anyhow::Result;
use std::fs::File;
#[cfg(not(target_os = "android"))]
use std::path::PathBuf;
use tauri::{AppHandle, State};
#[cfg(desktop)]
use tauri_plugin_dialog::DialogExt;

#[tauri::command]
pub async fn share_file(app: AppHandle, device: State<'_, Device>, id: u64) -> Result<(), String> {
    let path = device.service.received_path(id).map_err(message)?;
    #[cfg(target_vendor = "apple")]
    return crate::apple::share(app, path).await.map_err(message);
    #[cfg(target_os = "android")]
    return tokio::task::spawn_blocking(move || crate::android::share(&app, &path))
        .await
        .map_err(message)?
        .map_err(message);
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        let _ = (app, path);
        Err("Open the containing folder to share this file".into())
    }
}

#[tauri::command]
pub async fn reveal_file(
    _app: AppHandle,
    device: State<'_, Device>,
    id: u64,
) -> Result<(), String> {
    let path = device.service.received_path(id).map_err(message)?;
    #[cfg(desktop)]
    {
        use tauri_plugin_opener::OpenerExt;
        _app.opener().reveal_item_in_dir(path).map_err(message)
    }
    #[cfg(mobile)]
    {
        let _ = path;
        Err("Use Save a copy to choose a folder".into())
    }
}

#[tauri::command]
pub async fn resend_file(
    device: State<'_, Device>,
    id: u64,
    peers: Vec<String>,
) -> Result<(), String> {
    let path = device.service.received_path(id).map_err(message)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("Invalid filename")?
        .to_owned();
    let file = File::open(&path).map_err(message)?;
    let source = crate::previews::Source::capture(&file, path);
    let ids = device
        .service
        .send_many(&peers, file, name)
        .map_err(message)?;
    device.outgoing.remember(&ids, source);
    Ok(())
}

#[tauri::command]
pub fn cancel_packing(device: State<'_, Device>, peer: String) {
    if let Some(cancel) = device
        .packing
        .lock()
        .unwrap()
        .get_mut(&peer)
        .and_then(Option::take)
    {
        let _ = cancel.send(());
    }
}

#[cfg(not(target_os = "android"))]
pub(super) async fn prepare_folder(
    device: &Device,
    peer: &str,
    path: PathBuf,
) -> Result<(File, String)> {
    struct Packing<'a>(&'a Device, &'a str);
    impl Drop for Packing<'_> {
        fn drop(&mut self) {
            self.0.packing.lock().unwrap().remove(self.1);
        }
    }

    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    {
        let mut packing = device.packing.lock().unwrap();
        anyhow::ensure!(
            !packing.contains_key(peer),
            "Already preparing a folder for this device"
        );
        packing.insert(peer.into(), Some(cancel));
    }
    let _packing = Packing(device, peer);
    tokio::select! {
        biased;
        _ = cancelled => anyhow::bail!("Folder preparation cancelled"),
        result = crate::folders::prepare(path) => result,
    }
}

#[cfg(not(target_os = "android"))]
pub(super) async fn send_folder(device: &Device, peer: &str, path: PathBuf) -> Result<()> {
    let (file, name) = prepare_folder(device, peer, path).await?;
    device.service.send_folder(peer, file, name)?;
    Ok(())
}

#[cfg(desktop)]
pub(super) async fn directory(app: AppHandle) -> Result<Option<PathBuf>> {
    tokio::task::spawn_blocking(move || {
        app.dialog()
            .file()
            .blocking_pick_folder()
            .map(|path| path.into_path().map_err(anyhow::Error::from))
            .transpose()
    })
    .await?
}

#[tauri::command]
pub async fn pick_folder(
    app: AppHandle,
    device: State<'_, Device>,
    peer: String,
) -> Result<(), String> {
    device.service.warm_peer(&peer);
    #[cfg(target_os = "ios")]
    let Some(grant) = crate::apple::directory(app, true).await.map_err(message)?
    else {
        return Ok(());
    };
    #[cfg(target_os = "ios")]
    let path = grant.path.clone();
    #[cfg(desktop)]
    let Some(path) = directory(app).await.map_err(message)?
    else {
        return Ok(());
    };
    #[cfg(not(target_os = "android"))]
    return send_folder(&device, &peer, path).await.map_err(message);
    #[cfg(target_os = "android")]
    {
        let _ = (app, device, peer);
        Err("Select a ZIP file".into())
    }
}

#[tauri::command]
pub async fn export_file(
    app: AppHandle,
    device: State<'_, Device>,
    id: u64,
) -> Result<bool, String> {
    let path = device.service.received_path(id).map_err(message)?;
    #[cfg(target_os = "ios")]
    return crate::apple::export(app, path).await.map_err(message);
    #[cfg(target_os = "android")]
    return tokio::task::spawn_blocking(move || crate::android::export(&app, &path))
        .await
        .map_err(message)?
        .map_err(message);
    #[cfg(desktop)]
    {
        #[cfg(target_os = "macos")]
        let dest = {
            // The sandbox must also allow the temporary copy in this directory.
            let Some(folder) = directory(app).await.map_err(message)? else {
                return Ok(false);
            };
            folder.join(path.file_name().ok_or("Invalid filename")?)
        };
        #[cfg(not(target_os = "macos"))]
        let dest = {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Invalid filename")?
                .to_owned();
            let Some(dest) = tokio::task::spawn_blocking(move || {
                app.dialog().file().set_file_name(name).blocking_save_file()
            })
            .await
            .map_err(message)?
            else {
                return Ok(false);
            };
            dest.into_path().map_err(message)?
        };
        let service = device.service.clone();
        service
            .save_received(id, dest, false)
            .await
            .map_err(message)?;
        Ok(true)
    }
}

#[tauri::command]
pub async fn move_file(app: AppHandle, device: State<'_, Device>, id: u64) -> Result<bool, String> {
    #[cfg(not(target_os = "android"))]
    {
        let path = device.service.received_path(id).map_err(message)?;
        let name = path
            .file_name()
            .context("Invalid filename")
            .map_err(message)?;
        #[cfg(target_os = "ios")]
        let Some(grant) = crate::apple::directory(app, false).await.map_err(message)?
        else {
            return Ok(false);
        };
        #[cfg(target_os = "ios")]
        let folder = grant.path.clone();
        #[cfg(desktop)]
        let Some(folder) = directory(app).await.map_err(message)?
        else {
            return Ok(false);
        };
        device
            .service
            .save_received(id, folder.join(name), true)
            .await
            .map_err(message)?;
        Ok(true)
    }
    #[cfg(target_os = "android")]
    {
        let _ = (app, device, id);
        Err("Use Save a copy to choose a folder".into())
    }
}
