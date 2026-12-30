use anyhow::{ensure, Context, Result};
use std::{
    ffi::{c_char, CString},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
};
use tauri::AppHandle;

unsafe extern "C" {
    fn parcel_thumbnail(path: *const c_char, out: *mut u8, capacity: usize) -> usize;
}

pub async fn thumbnail(_app: AppHandle, path: PathBuf) -> Result<Vec<u8>> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
    let slot = SLOTS.acquire().await?;
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let file = CString::new(path.as_os_str().as_bytes())?;
        let mut png = vec![0u8; 512 * 1024];
        // The native call copies at most capacity bytes before returning.
        let n = unsafe { parcel_thumbnail(file.as_ptr(), png.as_mut_ptr(), png.len()) };
        ensure!(n > 0 && n <= png.len(), "No thumbnail available");
        png.truncate(n);
        Ok(png)
    })
    .await?
}

#[cfg(target_os = "macos")]
pub async fn open(app: AppHandle, path: PathBuf) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    let path = path.to_str().context("Invalid file path")?;
    app.opener().open_path(path, None::<&str>)?;
    Ok(())
}

#[cfg(target_os = "ios")]
pub use ios::{choose_folder, directory, export, open, saved_folder, share};

#[cfg(target_os = "macos")]
pub async fn pick_item(app: &AppHandle, peer: &str) -> Result<Option<PathBuf>> {
    use std::ffi::{c_void, CStr, OsStr};
    use tauri::Manager;
    use tokio::sync::oneshot;
    type Reply = oneshot::Sender<Result<Option<PathBuf>>>;
    unsafe extern "C" {
        fn parcel_mac_pick_item(
            view: *mut c_void,
            peer: *const c_char,
            reply: extern "C" fn(*mut c_void, *const c_char, bool),
            context: *mut c_void,
        );
    }
    extern "C" fn selected(ctx: *mut c_void, path: *const c_char, ok: bool) {
        let tx = unsafe { Box::from_raw(ctx.cast::<Reply>()) };
        let result = if !ok {
            Err(anyhow::anyhow!("Could not open the file picker"))
        } else if path.is_null() {
            Ok(None)
        } else {
            let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
            Ok(Some(OsStr::from_bytes(bytes).into()))
        };
        let _ = tx.send(result);
    }
    let name = CString::new(peer)?;
    let (tx, rx) = oneshot::channel::<Result<Option<PathBuf>>>();
    app.get_webview_window("main")
        .context("Window unavailable")?
        .with_webview(move |view| {
            let context = Box::into_raw(Box::new(tx)).cast();
            unsafe { parcel_mac_pick_item(view.inner(), name.as_ptr(), selected, context) };
        })?;
    rx.await?
}

#[cfg(target_os = "macos")]
pub async fn share(app: AppHandle, path: PathBuf) -> Result<()> {
    use tauri::Manager;
    unsafe extern "C" {
        fn parcel_mac_share(view: *mut std::ffi::c_void, path: *const c_char) -> bool;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let file = CString::new(path.as_os_str().as_bytes())?;
    app.get_webview_window("main")
        .context("Window unavailable")?
        .with_webview(move |view| {
            let _ = tx.send(unsafe { parcel_mac_share(view.inner(), file.as_ptr()) });
        })?;
    ensure!(rx.await?, "Window unavailable");
    Ok(())
}

#[cfg(target_os = "ios")]
mod ios {
    use super::*;
    use std::ffi::{c_void, CStr, OsStr};
    use tauri::Manager;
    use tokio::sync::oneshot;

    pub struct Access {
        pub path: PathBuf,
        token: usize,
    }

    impl Drop for Access {
        fn drop(&mut self) {
            if self.token != 0 {
                unsafe { parcel_release_access(self.token as *mut c_void) }
            }
        }
    }

    type FolderReply = oneshot::Sender<Result<Option<Access>>>;

    unsafe extern "C" {
        fn parcel_open(controller: *mut c_void, path: *const c_char, share: bool) -> bool;
        fn parcel_saved_folder(out: *mut c_char, capacity: usize) -> bool;
        fn parcel_release_access(access: *mut c_void);
        fn parcel_pick(
            controller: *mut c_void,
            action: i32,
            file: *const c_char,
            reply: extern "C" fn(*mut c_void, *const c_char, bool, *mut c_void),
            context: *mut c_void,
        );
    }

    pub async fn open(app: AppHandle, path: PathBuf) -> Result<()> {
        present(app, path, false).await
    }

    pub async fn share(app: AppHandle, path: PathBuf) -> Result<()> {
        present(app, path, true).await
    }

    async fn present(app: AppHandle, path: PathBuf, share: bool) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let file = CString::new(path.as_os_str().as_bytes())?;
        app.get_webview_window("main")
            .context("Window unavailable")?
            .with_webview(move |view| {
                let shown = unsafe { parcel_open(view.view_controller(), file.as_ptr(), share) };
                let _ = tx.send(shown);
            })?;
        ensure!(rx.await?, "Close the current sheet and try again");
        Ok(())
    }

    pub fn saved_folder() -> Option<PathBuf> {
        let mut path = [0; 4096];
        if !unsafe { parcel_saved_folder(path.as_mut_ptr(), path.len()) } {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(path.as_ptr()) }.to_bytes();
        Some(OsStr::from_bytes(bytes).into())
    }

    extern "C" fn selected(
        context: *mut c_void,
        path: *const c_char,
        ok: bool,
        token: *mut c_void,
    ) {
        // The picker consumes its reply exactly once, including on cancellation.
        let tx = unsafe { Box::from_raw(context.cast::<FolderReply>()) };
        let result = if !ok {
            Err(anyhow::anyhow!("Could not access that folder"))
        } else if path.is_null() {
            Ok(None)
        } else {
            let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
            Ok(Some(Access {
                path: OsStr::from_bytes(bytes).into(),
                token: token as usize,
            }))
        };
        let _ = tx.send(result);
    }

    pub async fn choose_folder(app: AppHandle) -> Result<Option<PathBuf>> {
        Ok(pick(app, 0, None).await?.map(|grant| grant.path.clone()))
    }

    pub async fn directory(app: AppHandle, sending: bool) -> Result<Option<Access>> {
        pick(app, if sending { 3 } else { 2 }, None).await
    }

    pub async fn export(app: AppHandle, source: PathBuf) -> Result<bool> {
        Ok(
            pick(app, 1, Some(CString::new(source.as_os_str().as_bytes())?))
                .await?
                .is_some(),
        )
    }

    async fn pick(app: AppHandle, action: i32, file: Option<CString>) -> Result<Option<Access>> {
        let (tx, rx) = oneshot::channel::<Result<Option<Access>>>();
        app.get_webview_window("main")
            .context("Window unavailable")?
            .with_webview(move |view| {
                let context = Box::into_raw(Box::new(tx)).cast();
                unsafe {
                    parcel_pick(
                        view.view_controller(),
                        action,
                        file.as_ref().map_or(std::ptr::null(), |f| f.as_ptr()),
                        selected,
                        context,
                    )
                };
            })?;
        rx.await?
    }
}

#[cfg(target_os = "ios")]
pub fn share_contacts(state_dir: &std::path::Path, service: &parcel_core::Service) {
    unsafe extern "C" {
        fn parcel_share_publish(dir: *const c_char, label: *const c_char, id: *const c_char);
    }
    let net = service.network();
    let Ok(name) = CString::new(net.name()) else {
        return;
    };
    let Ok(id) = CString::new(net.id()) else {
        return;
    };
    let Ok(path) = CString::new(state_dir.as_os_str().as_bytes()) else {
        return;
    };
    unsafe { parcel_share_publish(path.as_ptr(), name.as_ptr(), id.as_ptr()) }
}
