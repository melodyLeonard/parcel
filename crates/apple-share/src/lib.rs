use std::{
    ffi::{CStr, CString, c_char},
    fs::File,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use parcel_core::Service;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Request {
    Start {
        folder: PathBuf,
        name: String,
    },
    Status,
    Send {
        peer: String,
        path: PathBuf,
        name: String,
    },
    SendMany {
        peers: Vec<String>,
        path: PathBuf,
        name: String,
    },
    Pause {
        id: u64,
        paused: bool,
    },
    Close,
}

struct Session {
    runtime: Runtime,
    sender: Service,
}

static SESSION: OnceLock<Mutex<Option<Session>>> = OnceLock::new();

fn attachment(path: PathBuf) -> Result<File> {
    ensure!(
        path.is_absolute() && path.symlink_metadata()?.is_file(),
        "Invalid attachment"
    );
    Ok(File::open(path)?)
}

fn request(raw: &[u8]) -> Result<Value> {
    let request = serde_json::from_slice::<Request>(raw)?;
    let mut slot = SESSION
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if matches!(request, Request::Close | Request::Start { .. })
        && let Some(old) = slot.take()
    {
        old.runtime.block_on(async {
            let _ = tokio::time::timeout(Duration::from_millis(500), old.sender.close()).await;
        });
        old.runtime.shutdown_background();
    }
    if let Request::Start { folder, name } = request {
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .max_blocking_threads(12)
            .build()?;
        #[cfg(not(test))]
        let sender = runtime.block_on(Service::sender(&folder, &name))?;
        #[cfg(test)]
        let sender = runtime.block_on(tests::sender(&folder, &name))?;
        *slot = Some(Session { runtime, sender });
        return Ok(json!({}));
    }
    if matches!(request, Request::Close) {
        return Ok(json!({}));
    }
    let session = slot.as_ref().context("Sharing stopped")?;
    let _enter = session.runtime.enter();
    let service = &session.sender;
    match request {
        Request::Status => Ok(json!({
            "peers": service.network().peers(),
            "transfers": service.transfers(),
            "max_recipients": parcel_core::MAX_RECIPIENTS
        })),
        Request::Send { peer, path, name } => {
            let file = attachment(path)?;
            service.warm_peer(&peer);
            let id = service.send(&peer, file, name)?;
            Ok(json!({"id":id}))
        }
        Request::SendMany { peers, path, name } => {
            let ids = service.send_many(&peers, attachment(path)?, name)?;
            Ok(json!({"ids":ids}))
        }
        Request::Pause { id, paused } => {
            service.set_paused(id, paused)?;
            Ok(json!({}))
        }
        _ => unreachable!(),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn parcel_share_request(input: *const c_char) -> *mut c_char {
    if input.is_null() {
        return std::ptr::null_mut();
    }
    let result = std::panic::catch_unwind(|| request(unsafe { CStr::from_ptr(input) }.to_bytes()));
    let response = match result {
        Ok(Ok(data)) => data,
        Ok(Err(error)) => json!({"error":error.to_string()}),
        Err(_) => json!({"error":"Sharing stopped unexpectedly"}),
    };
    CString::new(response.to_string()).unwrap().into_raw()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn parcel_share_free(string: *mut c_char) {
    if !string.is_null() {
        drop(unsafe { CString::from_raw(string) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parcel_core::{Network, Phase};
    use std::path::Path;

    pub(super) async fn sender(state: &Path, name: &str) -> Result<Service> {
        let net = Network::loopback_sender(state, name).await?;
        Service::from_network(state, None, &[], net).await
    }

    fn invoke(value: Value) -> Value {
        let arg = CString::new(value.to_string()).unwrap();
        let result = unsafe { parcel_share_request(arg.as_ptr()) };
        assert!(!result.is_null());
        let parsed = serde_json::from_slice(unsafe { CStr::from_ptr(result) }.to_bytes()).unwrap();
        unsafe { parcel_share_free(result) };
        parsed
    }

    fn receive(receivers: &[&Service], name: &str) -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        loop {
            let mut finished = 0;
            for receiver in receivers {
                if let Some(job) = receiver.transfers().into_iter().find(|t| t.file == name) {
                    if job.phase == Phase::Offered {
                        receiver.decide(job.id, true)?;
                    }
                    if job.phase.finished() {
                        assert_eq!(job.phase, Phase::Complete);
                        finished += 1;
                    }
                }
            }
            if finished == receivers.len() {
                return Ok(());
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn share_lifecycle() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("sheet");
        let inbox = dir.path().join("inbox");
        let rt = Runtime::new()?;
        let open = |name: &str, path: &Path| {
            let state = dir.path().join(name);
            rt.block_on(async {
                let net = Network::loopback(&state, name).await?;
                Service::from_network(&state, Some(path), &[], net).await
            })
        };
        let receiver = open("Mac", &inbox)?;
        let other = open("Phone", &dir.path().join("other"))?;
        receiver.network().add(&other.network().invite())?;
        other.network().add(&receiver.network().invite())?;
        let address = receiver.network().id();
        let sheet = rt.block_on(sender(&state, "Tablet"))?;
        sheet.network().add(&receiver.network().invite())?;
        sheet.network().add(&other.network().invite())?;
        rt.block_on(sheet.close());
        drop(sheet);
        let start = invoke(json!({"action":"start", "folder":state, "name":"Tablet"}));
        assert_eq!(start, json!({}));
        let devices = invoke(json!({"action":"status"}));
        assert_eq!(devices["max_recipients"], parcel_core::MAX_RECIPIENTS);
        assert!(
            devices["peers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == address)
        );
        let source = dir.path().join("data");
        let bytes = vec![7; (8 << 20) + 3];
        std::fs::write(&source, &bytes)?;
        let sent = invoke(json!({"action":"send","peer":address,"path":source,"name":"Book.epub"}));
        assert!(sent["id"].is_u64(), "{sent}");
        receive(&[&receiver], "Book.epub")?;
        assert_eq!(std::fs::read(inbox.join("Book.epub"))?, bytes);
        let peers = [other.network().id(), address];
        let sent = invoke(json!({
            "action":"send_many", "peers":peers, "path":source, "name":"Shared.epub"
        }));
        let ids = sent["ids"].as_array().context("Missing transfer IDs")?;
        assert_eq!(ids.len(), peers.len());
        let status = invoke(json!({"action":"status"}));
        let transfers = status["transfers"]
            .as_array()
            .context("Missing transfers")?;
        for (id, peer) in ids.iter().zip(peers) {
            let transfer = transfers
                .iter()
                .find(|t| t["id"] == *id)
                .context("Unknown transfer")?;
            assert_eq!(transfer["peer_id"], peer);
            assert_eq!(transfer["group_size"], ids.len());
        }
        receive(&[&receiver, &other], "Shared.epub")?;
        for target in [&receiver, &other] {
            assert_eq!(std::fs::read(target.inbox().join("Shared.epub"))?, bytes);
        }
        assert_eq!(invoke(json!({"action":"close"})), json!({}));
        assert!(invoke(json!({"action":"status"}))["error"].is_string());
        rt.block_on(receiver.close());
        rt.block_on(other.close());
        Ok(())
    }
}
