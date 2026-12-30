mod actions;
#[cfg(target_os = "android")]
mod android;
#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(not(target_os = "android"))]
mod folders;
#[cfg(target_vendor = "apple")]
mod members;
mod qr;
#[cfg(target_vendor = "apple")]
mod scan;
mod share;

use std::{path::PathBuf, sync::Mutex, time::Instant};

use anyhow::{Context, Result};
use parcel_core::{Peer, Service, Transfer};
use serde::Serialize;
use tauri::{AppHandle, DragDropEvent, Manager, State, WindowEvent};
use tauri_plugin_clipboard_manager::ClipboardExt;
#[cfg(not(target_os = "macos"))]
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_fs::{FilePath, FsExt, OpenOptions};

type FolderJobs = std::collections::BTreeMap<String, Option<tokio::sync::oneshot::Sender<()>>>;

struct Device {
    #[cfg(target_os = "ios")]
    state_dir: PathBuf,
    service: Service,
    packing: Mutex<FolderJobs>,
    dropped: Mutex<Option<(Instant, PathBuf)>>,
}

#[derive(Serialize)]
struct Snapshot {
    selection: Option<share::Preview>,
    max_recipients: usize,
    id: String,
    name: String,
    invite: String,
    discovery: bool,
    mobile: bool,
    choose_folder: bool,
    can_share: bool,
    can_scan_qr: bool,
    can_export: bool,
    can_move: bool,
    can_reveal: bool,
    can_send_folder: bool,
    combined_picker: bool,
    packing: Vec<String>,
    inbox_label: String,
    peers: Vec<Peer>,
    transfers: Vec<Transfer>,
    inbox: PathBuf,
}

fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
fn snapshot(device: State<Device>, _app: AppHandle) -> Snapshot {
    let net = device.service.network();
    let transfers = device.service.transfers();
    #[cfg(target_os = "ios")]
    if let Some(main) = objc2::MainThreadMarker::new() {
        let app = objc2_ui_kit::UIApplication::sharedApplication(main);
        let busy = transfers
            .iter()
            .any(|t| !t.phase.finished() && t.phase != parcel_core::Phase::Paused);
        if app.isIdleTimerDisabled() != busy {
            app.setIdleTimerDisabled(busy);
        }
    }
    #[cfg(target_os = "android")]
    share::receive(&_app);
    let inbox = device.service.inbox();
    #[cfg(target_os = "ios")]
    let inbox_label = if inbox.ends_with("Documents/Downloads") {
        let model = if net.name().contains("iPad") {
            "iPad"
        } else {
            "iPhone"
        };
        format!("On My {model} › Parcel › Downloads")
    } else {
        format!(
            "Files › {}",
            inbox.file_name().unwrap_or_default().to_string_lossy()
        )
    };
    #[cfg(target_os = "android")]
    let inbox_label = "Downloads/Parcel".to_owned();
    #[cfg(desktop)]
    let inbox_label = _app
        .path()
        .home_dir()
        .ok()
        .and_then(|home| inbox.strip_prefix(home).ok())
        .map(|p| PathBuf::from("~").join(p))
        .unwrap_or_else(|| inbox.clone())
        .display()
        .to_string();
    Snapshot {
        max_recipients: parcel_core::MAX_RECIPIENTS,
        selection: _app
            .state::<Mutex<share::Selection>>()
            .lock()
            .unwrap()
            .preview(),
        id: net.id(),
        name: net.name().into(),
        invite: net.invite(),
        discovery: net.can_discover(),
        mobile: cfg!(mobile),
        peers: net.peers(),
        transfers,
        inbox,
        inbox_label,
        can_scan_qr: cfg!(target_vendor = "apple"),
        can_share: cfg!(any(target_vendor = "apple", target_os = "android")),
        can_move: cfg!(not(target_os = "android")),
        can_export: true,
        can_reveal: cfg!(desktop),
        can_send_folder: cfg!(not(target_os = "android")),
        combined_picker: cfg!(target_os = "macos"),
        packing: device.packing.lock().unwrap().keys().cloned().collect(),
        choose_folder: cfg!(target_os = "ios"),
    }
}

#[tauri::command]
async fn copy_invite(app: AppHandle, device: State<'_, Device>) -> Result<(), String> {
    app.clipboard()
        .write_text(device.service.network().invite())
        .map_err(message)
}

#[tauri::command]
async fn add_device(device: State<'_, Device>, invite: String) -> Result<(), String> {
    device.service.network().add(&invite).map_err(message)?;
    #[cfg(target_os = "ios")]
    apple::share_contacts(&device.state_dir, &device.service);
    Ok(())
}

#[tauri::command]
async fn forget(device: State<'_, Device>, peer: String) -> Result<(), String> {
    device.service.forget(&peer).map_err(message)?;
    #[cfg(target_os = "ios")]
    apple::share_contacts(&device.state_dir, &device.service);
    Ok(())
}

#[tauri::command]
fn decide(device: State<Device>, id: u64, accept: bool) -> Result<(), String> {
    device.service.decide(id, accept).map_err(message)
}

#[tauri::command]
async fn set_seeding(device: State<'_, Device>, id: u64, enabled: bool) -> Result<(), String> {
    let service = device.service.clone();
    if enabled {
        service.enable_seeding(id).await.map_err(message)
    } else {
        service.set_seeding(id, false).map_err(message)
    }
}

#[tauri::command]
async fn delete_received(
    _app: AppHandle,
    device: State<'_, Device>,
    id: u64,
) -> Result<(), String> {
    let service = device.service.clone();
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "android")]
        android::remove_download(&_app, &service.received_path(id)?)?;
        service.delete_received(id)
    })
    .await
    .map_err(message)?
    .map_err(message)
}

#[tauri::command]
fn cancel(device: State<Device>, id: u64) -> Result<(), String> {
    device.service.cancel(id).map_err(message)
}

fn read_file(app: &AppHandle, path: &FilePath) -> Result<(std::fs::File, String)> {
    let name = match path {
        #[cfg(target_os = "android")]
        FilePath::Url(url) if url.scheme() == "content" => {
            android::display_name(app, url.as_str())?
        }
        _ => path
            .clone()
            .into_path()?
            .file_name()
            .and_then(|s| s.to_str())
            .context("Invalid filename")?
            .to_owned(),
    };
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = app.fs().open(path.clone(), opts)?;
    Ok((file, name))
}

fn send(app: &AppHandle, device: &Device, peer: &str, path: FilePath) -> Result<()> {
    #[cfg(target_os = "ios")]
    let scope = share::Scope::new(app, &path);
    let (file, name) = read_file(app, &path)?;
    let id = device.service.send(peer, file, name)?;
    #[cfg(target_os = "ios")]
    if let Some(scope) = scope {
        scope.until_done(&device.service, vec![id]);
    }
    #[cfg(not(target_os = "ios"))]
    let _ = id;
    Ok(())
}

#[tauri::command]
async fn warm_peer(device: State<'_, Device>, peer: String) -> Result<(), String> {
    device.service.warm_peer(&peer);
    Ok(())
}

#[tauri::command]
async fn pick_file(app: AppHandle, device: State<'_, Device>, peer: String) -> Result<(), String> {
    device.service.warm_peer(&peer);
    #[cfg(target_os = "macos")]
    {
        let target = device
            .service
            .network()
            .peers()
            .into_iter()
            .find(|p| p.id == peer)
            .ok_or("Device no longer available")?;
        let Some(path) = apple::pick_item(&app, &target.name)
            .await
            .map_err(message)?
        else {
            return Ok(());
        };
        send_path(&app, &device, &peer, path).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let dialog = app.dialog().file();
        let path = tokio::task::spawn_blocking(move || dialog.blocking_pick_file())
            .await
            .map_err(message)?;
        if let Some(path) = path {
            send(&app, &device, &peer, path).map_err(message)?;
        }
        Ok(())
    }
}

fn take_drop(dropped: &Mutex<Option<(Instant, PathBuf)>>) -> Result<PathBuf, String> {
    dropped
        .lock()
        .unwrap()
        .take()
        .filter(|(at, _)| at.elapsed().as_secs() < 4)
        .map(|(_, path)| path)
        .ok_or_else(|| "Drop one file or folder".into())
}

#[tauri::command]
async fn send_drop(app: AppHandle, device: State<'_, Device>, peer: String) -> Result<(), String> {
    let path = take_drop(&device.dropped)?;
    device.service.warm_peer(&peer);
    send_path(&app, &device, &peer, path).await
}

async fn send_path(
    app: &AppHandle,
    device: &Device,
    peer: &str,
    path: PathBuf,
) -> Result<(), String> {
    #[cfg(desktop)]
    if path.is_dir() {
        return actions::send_folder(device, peer, path)
            .await
            .map_err(message);
    }
    send(app, device, peer, FilePath::Path(path)).map_err(message)
}

#[tauri::command]
fn pause(device: State<Device>, id: u64) -> Result<(), String> {
    device.service.set_paused(id, true).map_err(message)
}

#[tauri::command]
fn resume(device: State<Device>, id: u64) -> Result<(), String> {
    device.service.set_paused(id, false).map_err(message)
}

#[tauri::command]
async fn open_file(app: AppHandle, device: State<'_, Device>, id: u64) -> Result<(), String> {
    let path = device.service.received_path(id).map_err(message)?;
    #[cfg(target_vendor = "apple")]
    return apple::open(app, path).await.map_err(message);
    #[cfg(target_os = "android")]
    return tokio::task::spawn_blocking(move || android::open(&app, &path))
        .await
        .map_err(message)?
        .map_err(message);
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        use tauri_plugin_opener::OpenerExt;
        let ext = path
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            ext.as_str(),
            "exe"
                | "scr"
                | "bat"
                | "cmd"
                | "lnk"
                | "com"
                | "msi"
                | "vbs"
                | "ps1"
                | "desktop"
                | "url"
                | "run"
                | "sh"
        ) {
            return app.opener().reveal_item_in_dir(path).map_err(message);
        }
        app.opener()
            .open_path(path.to_str().ok_or("Invalid path")?, None::<&str>)
            .map_err(message)
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod desktop;

#[tauri::command]
async fn thumbnail(
    _app: AppHandle,
    device: State<'_, Device>,
    id: u64,
) -> Result<tauri::ipc::Response, String> {
    let path = device.service.received_path(id).map_err(message)?;
    #[cfg(target_vendor = "apple")]
    let bytes = apple::thumbnail(_app, path).await.map_err(message)?;
    #[cfg(target_os = "android")]
    let bytes = tokio::task::spawn_blocking(move || android::thumbnail(&_app, &path))
        .await
        .map_err(message)?
        .map_err(message)?;
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    let bytes = tokio::task::spawn_blocking(move || desktop::thumbnail(&path))
        .await
        .map_err(message)?
        .map_err(message)?;
    Ok(tauri::ipc::Response::new(bytes))
}

#[cfg(desktop)]
#[tauri::command]
async fn open_downloads(app: AppHandle, device: State<'_, Device>) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let folder = device.service.inbox();
    app.opener()
        .open_path(
            folder.to_str().ok_or("Invalid download folder")?,
            None::<&str>,
        )
        .map_err(message)
}

#[tauri::command]
async fn choose_folder(_app: AppHandle, _device: State<'_, Device>) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    if let Some(folder) = apple::choose_folder(_app).await.map_err(message)? {
        _device.service.set_inbox(folder).map_err(message)?;
    }
    Ok(())
}

#[cfg(target_os = "ios")]
fn device_name(_: &AppHandle) -> String {
    let mut sys = std::mem::MaybeUninit::<libc::utsname>::uninit();
    if unsafe { libc::uname(sys.as_mut_ptr()) } == 0 {
        let sys = unsafe { sys.assume_init() };
        let model = unsafe { std::ffi::CStr::from_ptr(sys.machine.as_ptr()) };
        if matches!(model.to_bytes(), b"iPad15,7" | b"iPad15,8") {
            return "iPad (A16)".into();
        }
    }
    let main = objc2::MainThreadMarker::new().expect("UIKit main thread");
    objc2_ui_kit::UIDevice::currentDevice(main)
        .name()
        .to_string()
}

#[cfg(not(target_os = "ios"))]
fn device_name(_app: &AppHandle) -> String {
    #[cfg(target_os = "android")]
    if let Ok(name) = android::name(_app) {
        if !name.is_empty() && name.len() <= 96 {
            return name;
        }
    }
    parcel_core::device_name()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init());
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_opener::init());
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::init());
    builder
        .setup(|app| {
            let state = app.path().app_local_data_dir()?;
            #[cfg(desktop)]
            let inbox = app.path().download_dir()?.join("Parcel");
            #[cfg(target_os = "ios")]
            let local_inboxes = [
                app.path().document_dir()?.join("Downloads"),
                app.path().document_dir()?.join("Received"),
            ];
            #[cfg(target_os = "ios")]
            let inbox = apple::saved_folder().unwrap_or_else(|| local_inboxes[0].clone());
            #[cfg(not(target_os = "ios"))]
            let local_inboxes = [];
            #[cfg(target_os = "android")]
            let inbox = state.join("Received");
            let local = std::env::var_os("PARCEL_LOCAL_ONLY").is_some();
            let service = tauri::async_runtime::block_on(Service::start_with_history(
                &state,
                &inbox,
                &device_name(app.handle()),
                local,
                &local_inboxes,
            ))?;
            #[cfg(target_os = "ios")]
            service.enable_folder_extraction();
            if std::env::var_os("PARCEL_PRINT_INVITE").is_some() {
                println!(
                    "Parcel device {} {}",
                    service.network().id(),
                    service.network().invite()
                );
            }
            #[cfg(target_os = "android")]
            {
                let app = app.handle().clone();
                service.set_publisher(move |path| android::publish(&app, path));
            }
            #[cfg(target_os = "ios")]
            apple::share_contacts(&state, &service);
            app.manage(Mutex::new(share::Selection::default()));
            app.manage(Device {
                #[cfg(target_os = "ios")]
                state_dir: state,
                service,
                packing: Default::default(),
                dropped: Mutex::new(None),
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event {
                *window.state::<Device>().dropped.lock().unwrap() =
                    (paths.len() == 1).then(|| (Instant::now(), paths[0].clone()));
            }
        })
        .invoke_handler(tauri::generate_handler![
            snapshot,
            #[cfg(any(target_os = "macos", target_os = "android"))]
            share::share_selection,
            share::pick_for_group,
            #[cfg(desktop)]
            share::stage_drop,
            share::send_selection,
            share::clear_selection,
            #[cfg(target_vendor = "apple")]
            scan::scan_invite_qr,
            qr::invite_qr,
            qr::import_invite_qr,
            qr::preview_invite,
            copy_invite,
            add_device,
            forget,
            decide,
            cancel,
            warm_peer,
            pick_file,
            send_drop,
            actions::share_file,
            actions::export_file,
            actions::move_file,
            actions::reveal_file,
            actions::resend_file,
            actions::pick_folder,
            actions::cancel_packing,
            #[cfg(target_vendor = "apple")]
            members::list_folder,
            #[cfg(target_vendor = "apple")]
            members::prepare_folder_delete,
            #[cfg(target_vendor = "apple")]
            members::cancel_folder_delete,
            #[cfg(target_vendor = "apple")]
            members::delete_folder,
            #[cfg(target_vendor = "apple")]
            members::open_member,
            #[cfg(target_vendor = "apple")]
            members::share_member,
            delete_received,
            set_seeding,
            open_file,
            thumbnail,
            pause,
            resume,
            #[cfg(desktop)]
            open_downloads,
            choose_folder
        ])
        .build(tauri::generate_context!())
        .expect("Could not start Parcel")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = event {
                share::opened(app, urls);
                return;
            }
            if let tauri::RunEvent::Exit = event {
                tauri::async_runtime::block_on(app.state::<Device>().service.close());
            }
        });
}
