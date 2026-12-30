use std::ffi::{c_char, c_void, CStr};
use tauri::{AppHandle, Manager};
use tokio::sync::oneshot;

type ScanResult = Result<Option<String>, String>;
type Reply = oneshot::Sender<ScanResult>;

unsafe extern "C" {
    fn parcel_scan_invite(
        host: *mut c_void,
        image: bool,
        reply: extern "C" fn(*mut c_void, *const c_char, bool),
        context: *mut c_void,
    );
}

extern "C" fn decoded(context: *mut c_void, text: *const c_char, failed: bool) {
    // Native completion runs once on the main thread. Its string is borrowed for this call.
    let reply = unsafe { Box::from_raw(context.cast::<Reply>()) };
    let result = if text.is_null() {
        Ok(None)
    } else {
        match unsafe { CStr::from_ptr(text) }.to_str() {
            Err(_) => Err("Invalid QR code".into()),
            Ok(message) if failed => Err(message.into()),
            Ok(code) => crate::qr::validate_invite(code).map(Some),
        }
    };
    let _ = reply.send(result);
}

#[tauri::command]
pub(crate) async fn scan_invite_qr(app: AppHandle, image: bool) -> ScanResult {
    let (tx, rx) = oneshot::channel::<ScanResult>();
    app.get_webview_window("main")
        .ok_or("Window unavailable")?
        .with_webview(move |view| {
            #[cfg(target_os = "macos")]
            let host = view.inner();
            #[cfg(target_os = "ios")]
            let host = view.view_controller();
            let context = Box::into_raw(Box::new(tx)).cast();
            unsafe { parcel_scan_invite(host, image, decoded, context) };
        })
        .map_err(|e| e.to_string())?;
    rx.await.map_err(|_| "Scanner closed unexpectedly")?
}
