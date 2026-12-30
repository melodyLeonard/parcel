mod activity;
mod apple_trials;
mod control;
mod device;
pub use device::device_name;
mod group;
mod internet;
mod pacing;
mod received;
mod session;
mod small;
mod storage;
mod swarm;
pub mod tuning;
#[cfg(target_vendor = "apple")]
mod unpack;
mod virtuals;
mod wan_probe;
mod warm;
mod workers;

use std::{
    collections::VecDeque,
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use pangolin::Node;
pub use parcel_network::{Network, NetworkMode, Peer, valid_name};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::{
    sync::{Semaphore, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

pub const MAX_RECIPIENTS: usize = swarm::MAX_HELPERS + 1;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Connecting,
    Waiting,
    Offered,
    Preparing,
    Transferring,
    Paused,
    Verifying,
    Extracting,
    Complete,
    Declined,
    Cancelled,
    Failed,
}

impl Phase {
    pub fn finished(self) -> bool {
        matches!(
            self,
            Self::Complete | Self::Declined | Self::Cancelled | Self::Failed
        )
    }
}

#[derive(Clone, Debug)]
pub struct QuicPathStats {
    pub sent: u64,
    pub received: u64,
    pub rtt_ms: u128,
    pub cwnd: u64,
    pub congestion_events: u64,
    pub lost_packets: u64,
}

#[derive(Clone, Debug)]
pub struct RelayStats {
    pub url: String,
    pub sent: u64,
    pub received: u64,
}

#[derive(Clone, Serialize, Debug)]
pub struct Transfer {
    pub id: u64,
    pub incoming: bool,
    pub peer_id: String,
    pub peer: String,
    pub file: String,
    pub folder: bool,
    pub size: u64,
    pub bytes: u64,
    pub pending_bytes: u64,
    pub resumed_bytes: u64,
    pub helper_bytes: u64,
    pub sources: usize,
    pub group_size: usize,
    pub can_seed: bool,
    pub seeding: bool,
    pub workers: usize,
    pub virtual_helpers: usize,
    pub apple_trial: u8,
    pub internet_trial: u8,
    pub quic_connections: usize,
    pub route: &'static str,
    #[serde(skip)]
    pub relay: Option<RelayStats>,
    #[serde(skip)]
    pub quic_path: Option<QuicPathStats>,
    pub can_pause: bool,
    pub paused_by_peer: bool,
    pub phase: Phase,
    pub error: Option<String>,
    pub saved_as: Option<PathBuf>,
    pub elapsed_ms: Option<u64>,
}

#[derive(Default, Clone, Copy, Serialize)]
struct Timing {
    verified_ms: Option<u64>,
    extraction_ms: Option<u64>,
    warm_before_accept_ms: Option<u64>,
    apple_ready_ms: Option<u64>,
    control_route: Option<&'static str>,
    ready_ms: Option<u64>,
    first_block_ms: Option<u64>,
    last_block_ms: Option<u64>,
}

struct Job {
    timing: Mutex<Timing>,
    info: Mutex<Transfer>,
    in_flight: AtomicU64,
    control: control::Control,
    stop: CancellationToken,
    started: Mutex<Option<(Instant, Duration)>>,
    stamp: Mutex<Option<received::Stamp>>,
    digest: std::sync::OnceLock<[u8; 32]>,
    answer: Mutex<Option<oneshot::Sender<bool>>>,
}

impl Job {
    fn discard(&self) {
        self.control.set(true, false);
        self.control.set(false, false);
        self.stop.cancel();
    }

    fn elapsed_ms(&self) -> Option<u64> {
        self.started.lock().map(|(at, paused)| {
            let (now, idle) = self.control.clock();
            now.saturating_duration_since(at)
                .saturating_sub(idle.saturating_sub(paused))
                .as_millis() as u64
        })
    }

    fn mark_ready(&self) {
        self.timing.lock().ready_ms = self.elapsed_ms();
    }

    fn mark_block(&self) {
        if let Some(ms) = self.elapsed_ms() {
            let mut timing = self.timing.lock();
            timing.first_block_ms.get_or_insert(ms);
            timing.last_block_ms = Some(ms);
        }
    }

    fn start_clock(&self) {
        *self.timing.lock() = Timing::default();
        *self.started.lock() = Some(self.control.clock());
    }

    fn snapshot(&self) -> Transfer {
        let current = self.info.lock();
        let mut info = current.clone();
        if !info.phase.finished() {
            let (local, remote) = self.control.flags();
            if matches!(info.phase, Phase::Transferring | Phase::Paused) {
                info.pending_bytes = self
                    .in_flight
                    .load(Ordering::Relaxed)
                    .min(info.size.saturating_sub(info.bytes));
            }
            if info.phase == Phase::Transferring && (local || remote) {
                info.phase = Phase::Paused;
                info.paused_by_peer = remote && !local;
            }
            info.elapsed_ms = self.elapsed_ms();
        }
        info
    }

    fn phase(&self, phase: Phase) {
        self.info.lock().phase = phase;
    }

    fn finish(&self, result: Result<Phase>) {
        let mut info = self.info.lock();
        if info.elapsed_ms.is_none() {
            info.elapsed_ms = self.elapsed_ms();
        }
        match result {
            Ok(phase) => info.phase = phase,
            Err(e) => {
                info.error = Some(format!("{e:#}"));
                info.phase = Phase::Failed;
            }
        }
    }
}

#[cfg(target_os = "android")]
type Publisher = Box<dyn Fn(&Path) -> Result<()> + Send + Sync>;

#[derive(Clone, Copy, PartialEq)]
enum Payload {
    File,
    Group { count: usize, folder: bool },
    Folder,
    AppleTrial,
    InternetTrial,
}

struct Inner {
    #[cfg(target_vendor = "apple")]
    extract_folders: std::sync::atomic::AtomicBool,
    #[cfg(target_vendor = "apple")]
    pending_delete: Mutex<Option<received::FolderDelete>>,
    warm: warm::Pool,
    waiting_warm: Semaphore,
    #[cfg(target_os = "android")]
    publisher: std::sync::OnceLock<Publisher>,
    net: Network,
    node: Node,
    virtuals: virtuals::Pool,
    inbox: Mutex<PathBuf>,
    receipts: PathBuf,
    #[cfg(target_os = "ios")]
    local_downloads: Option<PathBuf>,
    reserved: Arc<Mutex<u64>>,
    workers: Arc<Semaphore>,
    seeds: Mutex<std::collections::HashMap<u64, Arc<swarm::Seed>>>,
    live: Mutex<std::collections::HashMap<u64, std::sync::Weak<swarm::Live>>>,
    history: Mutex<VecDeque<Arc<Job>>>,
    next: AtomicU64,
    outgoing: Arc<Semaphore>,
}

#[derive(Clone)]
pub struct Service(Arc<Inner>);

impl Service {
    pub async fn sender(state: &Path, name: &str) -> Result<Self> {
        Self::open(state, None, name, NetworkMode::Automatic, &[]).await
    }

    pub async fn start_with_mode(
        state: &Path,
        inbox: &Path,
        name: &str,
        mode: NetworkMode,
    ) -> Result<Self> {
        Self::open(state, Some(inbox), name, mode, &[]).await
    }

    pub async fn start(state: &Path, inbox: &Path, name: &str, local_only: bool) -> Result<Self> {
        Self::start_with_history(state, inbox, name, local_only, &[]).await
    }

    pub async fn start_with_history(
        state: &Path,
        inbox: &Path,
        name: &str,
        local_only: bool,
        local_inboxes: &[PathBuf],
    ) -> Result<Self> {
        Self::open(
            state,
            Some(inbox),
            name,
            NetworkMode::standard(local_only),
            local_inboxes,
        )
        .await
    }

    async fn open(
        state: &Path,
        inbox: Option<&Path>,
        name: &str,
        mode: NetworkMode,
        local_inboxes: &[PathBuf],
    ) -> Result<Self> {
        let net = if inbox.is_some() {
            Network::bind_mode(state, name, mode).await?
        } else {
            Network::sender(state, name).await?
        };
        Self::from_network(state, inbox, local_inboxes, net).await
    }

    pub async fn from_network(
        state: &Path,
        inbox: Option<&Path>,
        local_inboxes: &[PathBuf],
        net: Network,
    ) -> Result<Self> {
        let receipts = state.join("received");
        let (history, next) = if let Some(inbox) = inbox {
            tokio::fs::create_dir_all(inbox).await?;
            received::load(&receipts, inbox, local_inboxes)?
        } else {
            (VecDeque::new(), 1)
        };
        let service = Self(Arc::new(Inner {
            #[cfg(target_vendor = "apple")]
            extract_folders: Default::default(),
            #[cfg(target_vendor = "apple")]
            pending_delete: Default::default(),
            warm: Default::default(),
            waiting_warm: Semaphore::new(6),
            #[cfg(target_os = "android")]
            publisher: Default::default(),
            net,
            node: Node::new(),
            virtuals: virtuals::Pool::new(state),
            inbox: Mutex::new(inbox.unwrap_or(state).into()),
            reserved: Default::default(),
            receipts,
            #[cfg(target_os = "ios")]
            local_downloads: local_inboxes.first().cloned(),
            history: Mutex::new(history),
            next: AtomicU64::new(next),
            workers: Arc::new(Semaphore::new(workers::capacity() * 2)),
            seeds: Default::default(),
            live: Default::default(),
            outgoing: Arc::new(Semaphore::new(MAX_RECIPIENTS)),
        }));
        if inbox.is_some() {
            service.listen();
        }
        Ok(service)
    }

    #[cfg(target_os = "android")]
    pub fn set_publisher(&self, publish: impl Fn(&Path) -> Result<()> + Send + Sync + 'static) {
        let _ = self.0.publisher.set(Box::new(publish));
    }

    #[cfg(target_vendor = "apple")]
    pub fn enable_folder_extraction(&self) {
        self.0.extract_folders.store(true, Ordering::Relaxed);
    }

    pub fn network(&self) -> &Network {
        &self.0.net
    }

    fn listen(&self) {
        let inner = Arc::downgrade(&self.0);
        let endpoint = self.0.net.endpoint.clone();
        let slots = Arc::new(Semaphore::new(40));
        let offers = Arc::new(Semaphore::new(8));
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let Some(state) = inner.upgrade() else { break };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let offers = offers.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    if let Ok(Ok(conn)) = timeout(Duration::from_secs(12), incoming).await
                        && Service(state).receive(&conn, &offers).await.is_err()
                    {
                        conn.close(1u32.into(), b"invalid offer");
                    }
                });
            }
        });
    }

    pub fn transfers(&self) -> Vec<Transfer> {
        self.0
            .history
            .lock()
            .iter()
            .map(|job| job.snapshot())
            .collect()
    }

    fn track(
        &self,
        peer_id: String,
        peer: String,
        file: String,
        size: u64,
        answer: Option<oneshot::Sender<bool>>,
        payload: Payload,
    ) -> Arc<Job> {
        let incoming = answer.is_some();
        let job = Arc::new(Job {
            timing: Default::default(),
            in_flight: AtomicU64::new(0),
            info: Mutex::new(Transfer {
                id: self.0.next.fetch_add(1, Ordering::Relaxed),
                incoming,
                peer_id,
                peer,
                file,
                folder: matches!(
                    payload,
                    Payload::Folder | Payload::Group { folder: true, .. }
                ),
                size,
                bytes: 0,
                pending_bytes: 0,
                resumed_bytes: 0,
                helper_bytes: 0,
                sources: 1,
                group_size: match payload {
                    Payload::Group { count, .. } => count,
                    _ => 0,
                },
                can_seed: false,
                seeding: false,
                workers: 0,
                virtual_helpers: 0,
                apple_trial: u8::from(payload == Payload::AppleTrial),
                internet_trial: u8::from(payload == Payload::InternetTrial),
                quic_connections: 0,
                route: "",
                relay: None,
                quic_path: None,
                can_pause: false,
                paused_by_peer: false,
                phase: if incoming {
                    Phase::Offered
                } else {
                    Phase::Connecting
                },
                error: None,
                saved_as: None,
                elapsed_ms: None,
            }),
            control: Default::default(),
            stop: CancellationToken::new(),
            answer: Mutex::new(answer),
            started: Default::default(),
            stamp: Default::default(),
            digest: Default::default(),
        });
        let mut history = self.0.history.lock();
        if history.len() >= 50
            && let Some(i) = history.iter().rposition(|job| {
                let info = job.info.lock();
                info.phase.finished() && info.saved_as.is_none()
            })
        {
            history.remove(i);
        }
        history.push_front(job.clone());
        job
    }

    fn job(&self, id: u64) -> Result<Arc<Job>> {
        self.0
            .history
            .lock()
            .iter()
            .find(|job| job.info.lock().id == id)
            .cloned()
            .context("Transfer no longer available")
    }

    pub fn decide(&self, id: u64, accept: bool) -> Result<()> {
        let job = self.job(id)?;
        let answer = job.answer.lock().take().context("No pending request")?;
        let mut info = job.info.lock();
        ensure!(info.phase == Phase::Offered, "Request expired");
        if accept {
            job.start_clock();
        }
        answer
            .send(accept)
            .map_err(|_| anyhow::anyhow!("Request expired"))?;
        info.phase = if accept {
            Phase::Preparing
        } else {
            Phase::Declined
        };
        Ok(())
    }

    pub fn set_paused(&self, id: u64, paused: bool) -> Result<()> {
        let job = self.job(id)?;
        let info = job.info.lock();
        ensure!(
            info.can_pause && info.phase == Phase::Transferring,
            "Transfer cannot be paused now"
        );
        drop(info);
        job.control.set(true, paused);
        Ok(())
    }

    pub fn inbox(&self) -> PathBuf {
        self.0.inbox.lock().clone()
    }

    pub fn set_inbox(&self, path: PathBuf) -> Result<()> {
        ensure!(path.is_dir(), "Choose a folder");
        *self.0.inbox.lock() = path;
        Ok(())
    }

    pub fn cancel(&self, id: u64) -> Result<()> {
        let job = self.job(id)?;
        ensure!(!job.info.lock().phase.finished(), "Transfer already ended");
        job.discard();
        Ok(())
    }

    pub fn send(&self, id: &str, file: File, name: String) -> Result<u64> {
        self.send_file(id, file, name, Payload::File)
    }

    pub fn send_many(&self, peers: &[String], file: File, name: String) -> Result<Vec<u64>> {
        self.send_batch(peers, file, name, Payload::File, true)
    }

    pub fn send_folder(&self, id: &str, file: File, name: String) -> Result<u64> {
        self.send_file(id, file, name, Payload::Folder)
    }

    pub fn send_folder_many(&self, peers: &[String], file: File, name: String) -> Result<Vec<u64>> {
        self.send_batch(peers, file, name, Payload::Folder, true)
    }

    pub fn benchmark_apple(&self, id: &str, file: File, name: String) -> Result<u64> {
        self.send_file(id, file, name, Payload::AppleTrial)
    }

    fn send_file(&self, id: &str, file: File, name: String, payload: Payload) -> Result<u64> {
        Ok(self.send_batch(&[id.into()], file, name, payload, false)?[0])
    }

    fn send_batch(
        &self,
        ids: &[String],
        file: File,
        name: String,
        payload: Payload,
        warm: bool,
    ) -> Result<Vec<u64>> {
        ensure!(
            (1..=MAX_RECIPIENTS).contains(&ids.len()),
            "Choose 1 to {MAX_RECIPIENTS} devices"
        );
        if payload == Payload::Folder {
            parcel_torrent::validate_name(
                name.strip_suffix(".zip").context("Missing folder name")?,
            )?;
        }
        parcel_torrent::validate_name(&name)?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "Select a regular file");
        ensure!(meta.len() <= session::MAX_FILE, "File exceeds 1 TiB");
        let devices = self.network().peers();
        let mut peers = Vec::with_capacity(ids.len());
        for (index, id) in ids.iter().enumerate() {
            ensure!(!ids[..index].contains(id), "Choose each device only once");
            peers.push(
                devices
                    .iter()
                    .find(|p| p.id == *id)
                    .context("Device no longer available")?,
            );
        }
        let mut slots = self
            .0
            .outgoing
            .clone()
            .try_acquire_many_owned(ids.len() as u32)
            .context("Please wait for a transfer to finish")?;
        let group = (ids.len() > 1).then(|| Arc::new(group::Group::new(ids.len())));
        let payload = if group.is_some() && group::supported(self.network(), meta.len()) {
            Payload::Group {
                count: ids.len(),
                folder: payload == Payload::Folder,
            }
        } else {
            payload
        };
        let file = Arc::new(file);
        let mut transfers = Vec::with_capacity(ids.len());
        for peer in peers {
            if warm {
                self.warm_peer(&peer.id);
            }
            let slot = slots.split(1).expect("Reserved one slot per recipient");
            let job = self.track(
                peer.id.clone(),
                peer.name.clone(),
                name.clone(),
                meta.len(),
                None,
                payload,
            );
            transfers.push(job.info.lock().id);
            let service = self.clone();
            let file = file.clone();
            let group = group.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let result = service.send_offer(&job, file, group.as_deref()).await;
                job.finish(result);
            });
        }
        Ok(transfers)
    }

    pub fn forget(&self, id: &str) -> Result<()> {
        self.network().forget(id)?;
        self.0.warm.forget(id);
        Ok(())
    }

    pub async fn close(&self) {
        self.0.warm.clear();
        for job in self.0.history.lock().iter() {
            job.stop.cancel()
        }
        for (_, seed) in self.0.seeds.lock().drain() {
            seed.stop.cancel();
        }
        self.0.net.close().await;
    }
}
