use std::{fs::File, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream};
use parcel_network::bulk;
use parcel_torrent::{self as torrent, Torrent};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
    time::timeout,
};

use crate::{
    Job, NetworkMode, Phase, RelayStats, Service, group, small, storage::Destination, swarm,
    virtuals, warm, workers,
};

pub const MAX_FILE: u64 = 1 << 40;
pub(super) const OFFER_TTL: Duration = Duration::from_secs(120);
const CANCELLED: u32 = 2;
const DECLINED: u32 = 3;
const FAILED: u32 = 4;
const CONTROL: u8 = 0x80;
const BULK: u8 = 0x40;
const DIRECT: u8 = 0x20;
pub(super) const COMMITTED: u8 = 1;
const REQUEST_GRANTS: u32 = 1 << 31;
const REQUEST_NODES: u32 = 1 << 30;
const REQUEST_NEARBY: u32 = 1 << 29;
const REQUEST_STANDBY: u32 = 1 << 28;
const REQUEST_GROUP: u32 = 1 << 27;

fn lane_limit(conn: &Connection, mode: NetworkMode, requested: usize) -> usize {
    let relay = conn.paths().iter().any(|path| {
        path.is_selected() && matches!(path.remote_addr(), iroh::TransportAddr::Relay(_))
    });
    if mode == NetworkMode::InternetOnly || relay {
        1
    } else {
        requested
    }
}

fn capabilities(conn: &Connection, size: u64, mode: NetworkMode) -> u8 {
    if mode == NetworkMode::InternetOnly {
        return CONTROL;
    }
    CONTROL
        | BULK
        | if bulk::can_compare(conn, size) {
            DIRECT
        } else {
            0
        }
}

#[derive(Serialize, Deserialize)]
struct Offer {
    sender: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender_kind: Option<String>,
    #[serde(default)]
    folder: bool,
    #[serde(default)]
    features: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    small: Option<u8>,
    #[serde(default)]
    request_window: u8,
    #[serde(default)]
    swarm: bool,
    #[serde(default)]
    group_size: usize,
    #[serde(default)]
    virtual_nodes: bool,
    #[serde(default)]
    shared_quic: bool,
    #[serde(default)]
    nearby: bool,
    #[serde(default)]
    early_direct: bool,
    #[serde(default)]
    standby: bool,
    #[serde(default)]
    apple_test: bool,
    #[serde(default)]
    apple_count: Option<usize>,
    name: String,
    size: u64,
}

impl Offer {
    fn apple_candidate(&self, conn: &Connection, incoming: bool, limit: usize) -> bulk::Candidate {
        if let Some(count) = self.apple_count
            && self.virtual_nodes
            && crate::tuning::COUNTS.contains(&count)
        {
            bulk::start_apple_trial(conn, incoming, count, 0)
        } else {
            bulk::start_direct(conn, incoming, limit.min(4))
        }
    }
    async fn read(rx: &mut RecvStream, n: u16) -> Result<Self> {
        ensure!(n <= 2048, "Offer too large");
        let mut buf = vec![0; usize::from(n)];
        rx.read_exact(&mut buf).await?;
        let offer: Self = serde_json::from_slice(&buf)?;
        ensure!(parcel_network::valid_name(&offer.sender), "Invalid sender");
        ensure!(offer.size <= MAX_FILE, "File too large");
        torrent::validate_name(&offer.name)?;
        if offer.group_size != 0 {
            ensure!(
                (2..=crate::MAX_RECIPIENTS).contains(&offer.group_size)
                    && offer.size >= swarm::MIN_SIZE
                    && offer.features & CONTROL != 0
                    && !offer.swarm
                    && !offer.apple_test,
                "Invalid group offer"
            );
        }
        if offer.folder {
            ensure!(!offer.apple_test, "Invalid folder offer");
            torrent::validate_name(
                offer
                    .name
                    .strip_suffix(".zip")
                    .context("Missing folder name")?,
            )?;
        }
        Ok(offer)
    }
}

fn scan_timeout(size: u64) -> Duration {
    Duration::from_secs(90 + (size >> 22))
}

pub(super) async fn connected(
    conn: &Connection,
    job: &Job,
    mode: NetworkMode,
    transfer: impl Future<Output = Result<Phase>>,
) -> Result<Phase> {
    if mode == NetworkMode::InternetOnly {
        let mut paths = conn.paths_stream();
        let path = timeout(Duration::from_secs(3), paths.wait_any(|p| p.is_selected()))
            .await?
            .context("No selected relay path")?;
        let iroh::TransportAddr::Relay(url) = path.remote_addr() else {
            bail!("Internet-only transfer requires a relay");
        };
        ensure!(url.scheme() == "https", "An HTTPS relay is required");
        job.info.lock().relay = Some(RelayStats {
            url: url.origin().ascii_serialization(),
            sent: 0,
            received: 0,
        });
    }
    tokio::pin!(transfer);
    let result = tokio::select! {
        biased;
        _ = job.stop.cancelled() => Ok(Phase::Cancelled),
        result = &mut transfer => result,
        _ = conn.closed() => Err(anyhow::anyhow!("Device disconnected")),
    };
    if let Some(relay) = &mut job.info.lock().relay {
        let stats = conn.stats();
        relay.sent = stats.udp_tx.bytes;
        relay.received = stats.udp_rx.bytes;
    }
    // A TCP lane can close just before the cancellation reason arrives over QUIC.
    if result.is_err()
        && let Ok(ConnectionError::ApplicationClosed(reason)) =
            timeout(Duration::from_millis(250), conn.closed()).await
    {
        match reason.error_code.into_inner() as u32 {
            CANCELLED => {
                job.discard();
                return Ok(Phase::Cancelled);
            }
            DECLINED => return Ok(Phase::Declined),
            _ => {}
        }
    }
    match result {
        Ok(Phase::Cancelled) => conn.close(CANCELLED.into(), b"cancelled"),
        Ok(Phase::Declined) => conn.close(DECLINED.into(), b"declined"),
        Err(_) => conn.close(FAILED.into(), b"transfer failed"),
        _ => {}
    }
    result
}

impl Service {
    pub(super) async fn send_offer(
        &self,
        job: &Arc<Job>,
        file: Arc<File>,
        group: Option<&group::Group>,
    ) -> Result<Phase> {
        let info = job.info.lock().clone();
        let (conn, mut warm) = tokio::select! {
            _ = job.stop.cancelled() => return Ok(Phase::Cancelled),
            conn = self.connect_for_offer(&info.peer_id,info.apple_trial!=0) => conn?,
        };
        let mode = self.0.net.mode();
        let replenish = warm.is_some();
        let result = connected(&conn, job, mode, async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            let usb = self.network().usb_only();
            let offer = Offer {
                sender: self.0.net.name(),
                sender_kind: self.0.net.kind(),
                folder: info.folder,
                features: if usb {
                    CONTROL | BULK
                } else {
                    capabilities(&conn, info.size, mode)
                },
                small: (info.size <= small::LIMIT).then_some(small::VERSION),
                request_window: torrent::MAX_WINDOW as u8,
                swarm: group.is_none() && !usb && self.can_swarm(conn.remote_id(), info.size),
                group_size: info.group_size,
                virtual_nodes: self.0.virtuals.enabled(mode, info.size),
                shared_quic: !usb && mode != NetworkMode::InternetOnly && !bulk::on_lan(&conn),
                nearby: !usb
                    && cfg!(target_vendor = "apple")
                    && mode == NetworkMode::Automatic
                    && info.size > 0
                    && !bulk::on_lan(&conn),
                early_direct: true,
                standby: warm.as_ref().is_some_and(warm::Probe::probing),
                apple_test: info.apple_trial != 0,
                apple_count: self.0.virtuals.apple_preference(&info.peer_id),
                name: info.file,
                size: info.size,
            };
            if offer.apple_test {
                crate::apple_trials::validate(&conn, info.size)?;
            }
            let bytes = serde_json::to_vec(&offer)?;
            tx.write_u16(bytes.len() as u16).await?;
            tx.write_all(&bytes).await?;
            job.phase(Phase::Waiting);
            let (limit, lane) = timeout(OFFER_TTL + Duration::from_secs(10), async {
                if let Some(probe) = &mut warm
                    && offer.small.is_some()
                {
                    return probe.wait_approval(&mut rx).await;
                }
                Ok((rx.read_u8().await?, None))
            })
            .await
            .context("Request expired")??;
            if offer.apple_test {
                ensure!(
                    limit == crate::apple_trials::ACCEPT,
                    "Update Parcel on the receiving Apple device"
                );
                let bench = crate::apple_trials::Series {
                    service: self,
                    conn: &conn,
                    job,
                    file,
                    tx: &mut tx,
                    rx: &mut rx,
                };
                job.control.supervise(&conn, bench.run()).await?;
                ensure!(
                    timeout(scan_timeout(info.size), rx.read_u8()).await?? == COMMITTED,
                    "Missing final delivery receipt"
                );
                self.network().remember_direct(&conn);
                conn.close(0u32.into(), b"delivered");
                return Ok(Phase::Complete);
            }
            if matches!(limit, small::ACCEPT | small::NEARBY) {
                ensure!(
                    offer.small == Some(small::VERSION),
                    "Unexpected inline transfer"
                );
                let nearby = limit == small::NEARBY;
                ensure!(!nearby || offer.nearby, "Unexpected nearby path");
                let _permit = workers::reserve(&self.0.workers, info.size, 1)?;
                job.start_clock();
                job.phase(Phase::Preparing);
                if usb {
                    job.info.lock().route = "USB";
                }
                small::transfer(&conn, job, &mut tx, &mut rx, file, nearby, lane).await?;
                job.info.lock().bytes = info.size;
                self.network().remember_direct(&conn);
                conn.close(0u32.into(), b"delivered");
                return Ok(Phase::Complete);
            }
            let control = limit & CONTROL != 0;
            let bulk = limit & BULK != 0;
            let direct = limit & DIRECT != 0;
            ensure!(!bulk || offer.features & BULK != 0, "Unsupported bulk path");
            ensure!(
                !direct || bulk && offer.features & DIRECT != 0,
                "Unsupported direct path"
            );
            let limit = limit & !(CONTROL | BULK | DIRECT);
            job.info.lock().can_pause = control;
            ensure!((1..=16).contains(&limit), "Invalid worker limit");
            job.start_clock();
            job.phase(Phase::Preparing);
            if warm.is_none() {
                self.0
                    .net
                    .prefer_direct(&conn, Duration::from_millis(900))
                    .await;
            }
            let mut max = lane_limit(&conn, mode, limit.into());
            if let Some(group) = group {
                max = max.min((workers::capacity() * 2 / group.count).max(1));
            }
            let mut permit = workers::reserve(&self.0.workers, info.size, max)?;
            let count = permit.num_permits();
            let mut alternate = direct.then(|| offer.apple_candidate(&conn, false, limit.into()));
            let (meta, digest) = if let Some(group) = group {
                group.prepare(file.clone(), offer.name).await?
            } else {
                torrent::prepare(file.clone(), offer.name).await?
            };
            ensure!(meta.len() == info.size, "File size changed");
            tx.write_u8(count as u8).await?;
            tx.write_all(&digest).await?;
            tx.write_u32(meta.as_bytes().len() as u32).await?;
            timeout(Duration::from_secs(90), tx.write_all(meta.as_bytes())).await??;
            let (skip, requests) = if control {
                timeout(scan_timeout(info.size), read_skip(&mut rx, &meta)).await??
            } else {
                (Vec::new(), 0)
            };
            let virtual_nodes = requests & REQUEST_NODES != 0;
            let nearby = requests & REQUEST_NEARBY != 0;
            if requests & REQUEST_STANDBY != 0 {
                ensure!(
                    offer.standby && direct && virtual_nodes && offer.virtual_nodes,
                    "Unexpected standby path"
                );
                alternate = Some(
                    alternate
                        .context("Missing direct path")?
                        .with_standby(warm.take().context("Missing standby")?.checked()),
                );
            }
            let mut membership = None;
            let assisted = if requests & REQUEST_GROUP != 0 {
                ensure!(
                    offer.group_size > 0 && requests & REQUEST_GRANTS == 0,
                    "Unexpected group request"
                );
                let group = group.context("Missing group")?;
                let member = group.join(conn.remote_id());
                tx.write_all(&group.id).await?;
                self.write_live_grants(
                    &mut tx,
                    group.id,
                    conn.remote_id(),
                    &member.helpers,
                    &digest,
                )
                .await?;
                membership = Some(member);
                true
            } else if requests & REQUEST_GRANTS != 0 {
                ensure!(offer.swarm, "Unexpected grant request");
                self.write_grants(&mut tx, conn.remote_id(), &digest)
                    .await?;
                let n = timeout(Duration::from_secs(10), rx.read_u8()).await??;
                ensure!(usize::from(n) <= swarm::MAX_HELPERS, "Invalid source count");
                n > 0
            } else {
                false
            };
            ensure!(
                !virtual_nodes || offer.virtual_nodes,
                "Unexpected virtual helper request"
            );
            ensure!(
                !nearby || (offer.nearby && bulk && !direct),
                "Unexpected nearby path"
            );
            let local = if nearby {
                timeout(
                    Duration::from_secs(8),
                    warm::nearby(&conn, &mut tx, &mut rx, false, count, warm.take()),
                )
                .await??
            } else {
                vec![]
            };
            let mut links = if virtual_nodes && local.is_empty() {
                let options = virtuals::Options {
                    incoming: false,
                    shared: offer.shared_quic,
                    size: info.size,
                    bulk,
                    direct,
                    alternate: alternate.take(),
                    slots: self
                        .0
                        .virtuals
                        .reserve_for(&conn, group.map_or(1, |g| g.count)),
                };
                Some(
                    timeout(
                        Duration::from_secs(35),
                        self.0.virtuals.connect(
                            &self.0.net.endpoint,
                            &conn,
                            &mut tx,
                            &mut rx,
                            options,
                        ),
                    )
                    .await??,
                )
            } else {
                None
            };
            let (lanes, route) = if !local.is_empty() {
                (local, "Apple direct TLS")
            } else if let Some(pool) = &mut links {
                (std::mem::take(&mut pool.lanes), pool.route)
            } else if bulk && info.size >= 8 << 20 {
                let alternate = alternate
                    .or_else(|| direct.then(|| bulk::start_direct(&conn, false, count.min(4))));
                timeout(
                    Duration::from_secs(15),
                    bulk::negotiate(&conn, &mut tx, &mut rx, false, count, alternate),
                )
                .await??
            } else {
                (Vec::new(), "QUIC")
            };
            job.info.lock().route = if usb { "USB" } else { route };
            if links.is_none() && !lanes.is_empty() {
                drop(permit.split(count - lanes.len()));
            }
            tx.finish()?;
            let profile = links.as_ref().map(virtuals::Links::key);
            let plan = workers::Plan {
                torrent: meta,
                file,
                count,
                request_window: usize::from(offer.request_window).clamp(1, torrent::MAX_WINDOW),
                private_relay: self.0.net.has_private_relay(),
                skip,
                lanes,
                links,
                verifier: None,
                helpers: vec![],
                live: None,
                assisted,
            };
            let run = workers::run(&self.0.node, &conn, job, plan);
            if control {
                job.control.supervise(&conn, run).await?;
            } else {
                run.await?;
            }
            drop(membership);
            drop(permit);
            job.phase(Phase::Verifying);
            let receipt = timeout(scan_timeout(info.size), rx.read_u8()).await??;
            ensure!(receipt == COMMITTED, "Missing delivery receipt");
            self.network().remember_direct(&conn);
            if assisted || profile.is_some() {
                let mut info = job.info.lock();
                if assisted {
                    info.helper_bytes = info.size - info.bytes;
                }
                info.bytes = info.size;
            }
            conn.close(0u32.into(), b"delivered");
            if let Some(key) = profile {
                self.0.virtuals.observe(job, key);
            }
            Ok(Phase::Complete)
        })
        .await;
        if replenish && matches!(result, Ok(Phase::Complete)) {
            self.warm_peer(&info.peer_id);
        }
        result
    }

    pub(super) async fn receive(
        &self,
        conn: &Connection,
        offers: &tokio::sync::Semaphore,
    ) -> Result<()> {
        let (tx, rx, n) = timeout(Duration::from_secs(12), async {
            let (tx, mut rx) = conn.accept_bi().await?;
            let n = rx.read_u16().await?;
            anyhow::Ok((tx, rx, n))
        })
        .await??;
        let (mut tx, mut rx, n, mut warm) = if n == warm::HELLO {
            let (tx, rx, n, probe) = self.accept_warm(conn, tx, rx).await?;
            (tx, rx, n, Some(probe))
        } else {
            (tx, rx, n, None)
        };
        if n == parcel_network::helpers::shared::MARKER {
            return parcel_network::helpers::shared::accept(conn, &mut tx, &mut rx).await;
        }
        let _offer = offers.try_acquire()?;
        if n == crate::internet::REQUEST {
            return self.receive_internet(conn, tx, rx).await;
        }
        if n == swarm::LIVE_REQUEST {
            return self.serve_live(conn, tx, rx).await;
        }
        if n == 0 {
            return self.serve_helper(conn, tx, rx).await;
        }
        let offer = timeout(Duration::from_secs(5), Offer::read(&mut rx, n)).await??;
        if offer.apple_test {
            ensure!(warm.is_none(), "Trials require a dedicated connection");
            crate::apple_trials::validate(conn, offer.size)?;
        }
        let peer_id = conn.remote_id().to_string();
        self.0
            .net
            .record_sender(conn, &offer.sender, offer.sender_kind.as_deref());
        let peer = offer.sender.clone();
        let (answer, decision) = oneshot::channel();
        #[cfg(target_vendor = "apple")]
        let extract = offer.folder
            && self
                .0
                .extract_folders
                .load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(target_vendor = "apple"))]
        let extract = false;
        let cooperative = offer.group_size > 0 && group::supported(self.network(), offer.size);
        let payload = if cooperative {
            crate::Payload::Group {
                count: offer.group_size,
                folder: extract,
            }
        } else if extract {
            crate::Payload::Folder
        } else if offer.apple_test {
            crate::Payload::AppleTrial
        } else {
            crate::Payload::File
        };
        let job = self.track(
            peer_id,
            peer,
            offer.name.clone(),
            offer.size,
            Some(answer),
            payload,
        );
        let mode = self.0.net.mode();
        let mut verified = None;
        let result = connected(conn, &job, mode, async {
            match timeout(OFFER_TTL, decision).await {
                Ok(Ok(false)) => return Ok(Phase::Declined),
                Ok(Ok(true)) => {}
                _ => bail!("Request expired"),
            }
            if let Some(probe) = &warm {
                job.timing.lock().warm_before_accept_ms = Some(probe.elapsed());
            }
            let dir = self.inbox();
            let staging = self.0.receipts.with_file_name("incoming");
            #[cfg(target_os = "ios")]
            let private = self.0.local_downloads.as_ref() == Some(&dir);
            #[cfg(not(target_os = "ios"))]
            let private = false;
            let dest_dir = if private {
                tokio::fs::create_dir_all(&staging).await?;
                staging.clone()
            } else {
                dir.clone()
            };
            let reserved = self.0.reserved.clone();
            let size = offer.size;
            let mut dst =
                tokio::task::spawn_blocking(move || Destination::new(&dest_dir, size, reserved))
                    .await??;
            if warm.is_none() {
                self.0
                    .net
                    .prefer_direct(conn, Duration::from_millis(1500))
                    .await;
            }
            if offer.apple_test {
                tx.write_u8(crate::apple_trials::ACCEPT).await?;
                let bench = crate::apple_trials::Series {
                    service: self,
                    conn,
                    job: &job,
                    file: dst.handle()?,
                    tx: &mut tx,
                    rx: &mut rx,
                };
                let digest = job.control.supervise(conn, bench.run()).await?;
                ensure!(!job.stop.is_cancelled(), "Cancelled");
                let path = dst.commit(&dir, &offer.name)?;
                let _ = job.digest.set(digest);
                self.remember(&job, path)?;
                self.network().remember_direct(conn);
                return Ok(Phase::Complete);
            }
            let mut permit = workers::reserve(
                &self.0.workers,
                size,
                lane_limit(conn, mode, if cooperative { 4 } else { workers::LIMIT }),
            )?;
            let max = permit.num_permits();
            let features = offer.features & capabilities(conn, size, mode);
            let control = features & CONTROL != 0;
            job.info.lock().can_pause = control;
            if size <= small::LIMIT && control && offer.small == Some(small::VERSION) {
                let file = dst.handle()?;
                let lane = if let Some(probe) = &mut warm {
                    let lane = probe.approve().await?;
                    job.timing.lock().apple_ready_ms = probe.ready_ms();
                    lane
                } else {
                    None
                };
                let nearby = warm.is_none()
                    && cfg!(target_vendor = "apple")
                    && mode == NetworkMode::Automatic
                    && offer.nearby
                    && features & BULK != 0
                    && !bulk::on_lan(conn);
                if lane.is_none() {
                    tx.write_u8(if nearby { small::NEARBY } else { small::ACCEPT })
                        .await?;
                }
                workers::selected_path(&job, conn);
                let control = job.info.lock().route;
                job.timing.lock().control_route = Some(control);
                let digest =
                    small::transfer(conn, &job, &mut tx, &mut rx, file.clone(), nearby, lane)
                        .await?;
                drop(permit);
                job.phase(Phase::Verifying);
                verify(file, digest, None).await?;
                job.info.lock().bytes = size;
                verified = Some((dst, dir, digest));
                return Ok(Phase::Verifying);
            }
            tx.write_u8(max as u8 | features).await?;
            let direct = features & (BULK | DIRECT) == BULK | DIRECT;
            let mut alternate = (direct && (!offer.virtual_nodes || offer.early_direct))
                .then(|| offer.apple_candidate(conn, true, max));
            let (count, digest, meta) =
                timeout(scan_timeout(size), read_manifest(&mut rx, max, size)).await??;
            ensure!(
                meta.name() == offer.name && meta.len() == size,
                "File differs from offer"
            );
            drop(permit.split(max - count));
            let slots = if control && offer.virtual_nodes && self.0.virtuals.enabled(mode, size) {
                self.0.virtuals.reserve(conn)
            } else {
                None
            };
            let nearby = cfg!(target_vendor = "apple")
                && mode == NetworkMode::Automatic
                && control
                && offer.nearby
                && features & BULK != 0
                && !direct
                && !bulk::on_lan(conn);
            let standby = offer.standby
                && slots.is_some()
                && alternate.is_some()
                && warm.as_ref().is_some_and(warm::Probe::probing);
            if standby {
                alternate = Some(
                    alternate
                        .context("Missing direct path")?
                        .with_standby(warm.take().context("Missing standby")?.checked()),
                );
            }
            let want_helpers = control && offer.swarm && self.can_swarm(conn.remote_id(), size);
            let skip = if control {
                let state = self.0.receipts.with_file_name("paused");
                let model = meta.clone();
                let current = job.clone();
                let downloads = dir.clone();
                let (resumed, bits) = tokio::task::spawn_blocking(move || {
                    let bits = dst.restore(&state, &downloads, &model, &digest, current)?;
                    anyhow::Ok((dst, bits))
                })
                .await??;
                dst = resumed;
                tx.write_u32(
                    bits.len() as u32
                        | if want_helpers { REQUEST_GRANTS } else { 0 }
                        | if slots.is_some() { REQUEST_NODES } else { 0 }
                        | if nearby { REQUEST_NEARBY } else { 0 }
                        | if standby { REQUEST_STANDBY } else { 0 }
                        | if cooperative { REQUEST_GROUP } else { 0 },
                )
                .await?;
                tx.write_all(&bits).await?;
                bits
            } else {
                Vec::new()
            };
            let live = if cooperative {
                let (id, grants) = timeout(Duration::from_secs(10), async {
                    let mut id = [0; 16];
                    rx.read_exact(&mut id).await?;
                    let grants = self
                        .read_live_grants(&mut rx, id, conn.remote_id(), &digest)
                        .await?;
                    ensure!(grants.len() < offer.group_size, "Too many group members");
                    anyhow::Ok((id, grants))
                })
                .await??;
                Some(self.join_live(&job, conn.remote_id(), id, grants, &digest, &meta))
            } else {
                None
            };
            let helpers = if want_helpers {
                let mut peers = timeout(
                    Duration::from_secs(10),
                    self.read_helpers(&mut rx, conn.remote_id(), &digest),
                )
                .await??;
                let resumed: usize = skip.iter().map(|byte| byte.count_ones() as usize).sum();
                peers.truncate((meta.piece_count() as usize).saturating_sub(resumed + 1));
                tx.write_u8(peers.len() as u8).await?;
                peers
            } else {
                vec![]
            };
            let local = if nearby {
                timeout(
                    Duration::from_secs(8),
                    warm::nearby(conn, &mut tx, &mut rx, true, count, warm.take()),
                )
                .await??
            } else {
                vec![]
            };
            let mut links = if slots.is_some() && local.is_empty() {
                let options = virtuals::Options {
                    incoming: true,
                    shared: offer.shared_quic && !bulk::on_lan(conn),
                    size,
                    bulk: features & BULK != 0,
                    direct,
                    alternate: alternate.take(),
                    slots,
                };
                Some(
                    timeout(
                        Duration::from_secs(35),
                        self.0.virtuals.connect(
                            &self.0.net.endpoint,
                            conn,
                            &mut tx,
                            &mut rx,
                            options,
                        ),
                    )
                    .await??,
                )
            } else {
                None
            };
            let (lanes, route) = if !local.is_empty() {
                (local, "Apple direct TLS")
            } else if let Some(pool) = &mut links {
                (std::mem::take(&mut pool.lanes), pool.route)
            } else if features & BULK != 0 && size >= 8 << 20 {
                let alternate = alternate
                    .or_else(|| direct.then(|| bulk::start_direct(conn, true, count.min(4))));
                timeout(
                    Duration::from_secs(15),
                    bulk::negotiate(conn, &mut tx, &mut rx, true, count, alternate),
                )
                .await??
            } else {
                (Vec::new(), "QUIC")
            };
            job.info.lock().route = route;
            if links.is_none() && !lanes.is_empty() {
                drop(permit.split(count - lanes.len()));
            }
            let file = dst.handle()?;
            let verifier = (control && private && size >= 32 << 20 && dst.staged_in(&staging))
                .then(|| torrent::Verifier::new(file.clone(), &meta, &skip));
            let plan = workers::Plan {
                torrent: meta,
                file: file.clone(),
                count,
                request_window: usize::from(offer.request_window).clamp(1, torrent::MAX_WINDOW),
                private_relay: self.0.net.has_private_relay(),
                skip,
                lanes,
                links,
                verifier: verifier.clone(),
                assisted: live.is_some() || !helpers.is_empty(),
                live,
                helpers,
            };
            let run = workers::run(&self.0.node, conn, &job, plan);
            if control {
                job.control.supervise(conn, run).await?;
            } else {
                run.await?;
            }
            drop(permit);
            job.phase(Phase::Verifying);
            verify(file, digest, verifier).await?;
            verified = Some((dst, dir, digest));
            Ok(Phase::Verifying)
        })
        .await;
        if cooperative {
            let id = job.info.lock().id;
            self.0.live.lock().remove(&id);
        }
        let result = match (result, verified) {
            (Ok(Phase::Verifying), Some((dst, dir, digest))) => {
                self.network().remember_direct(conn);
                self.commit(&job, dst, &dir, &offer.name, digest).await
            }
            (result, _) => result,
        };
        let delivered = matches!(result, Ok(Phase::Complete));
        #[cfg(target_os = "android")]
        if delivered && let Some(path) = job.snapshot().saved_as {
            let service = self.clone();
            let published = tokio::task::spawn_blocking(move || {
                if let Some(publish) = service.0.publisher.get() {
                    publish(&path)?;
                }
                anyhow::Ok(())
            })
            .await;
            if !matches!(published, Ok(Ok(()))) {
                job.info.lock().error =
                    Some("Saved in Parcel. Tap the file to retry saving to Downloads.".into());
            }
        }
        job.finish(result);
        if delivered {
            let _ = timeout(Duration::from_secs(10), acknowledge(&mut tx)).await;
        }
        Ok(())
    }

    async fn commit(
        &self,
        job: &Job,
        dst: Destination,
        dir: &std::path::Path,
        name: &str,
        digest: [u8; 32],
    ) -> Result<Phase> {
        if job.stop.is_cancelled() {
            return Ok(Phase::Cancelled);
        }
        job.timing.lock().verified_ms = job.elapsed_ms();
        #[cfg(target_vendor = "apple")]
        if job.info.lock().folder {
            job.phase(Phase::Extracting);
            let archive = dst.handle()?.try_clone()?;
            let output = dir.to_owned();
            let expected = name
                .strip_suffix(".zip")
                .context("Invalid folder")?
                .to_owned();
            let stop = job.stop.clone();
            let started = std::time::Instant::now();
            let result = tokio::task::spawn_blocking(move || {
                crate::unpack::extract(archive, &output, &expected, || stop.is_cancelled())
            })
            .await;
            job.timing.lock().extraction_ms = Some(started.elapsed().as_millis() as u64);
            match result {
                Ok(Ok(folder)) => {
                    drop(dst);
                    if let Err(e) = self.remember(job, folder) {
                        job.info.lock().error =
                            Some(format!("Folder saved, but could not save history: {e}"));
                    }
                    return Ok(Phase::Complete);
                }
                _ if job.stop.is_cancelled() => return Ok(Phase::Cancelled),
                _ => {
                    let mut info = job.info.lock();
                    info.folder = false;
                    info.error =
                        Some("Couldn’t unpack this folder. Saved the original ZIP instead.".into());
                }
            }
        }
        let path = dst.commit(dir, name)?;
        let _ = job.digest.set(digest);
        if let Err(e) = self.remember(job, path) {
            job.info.lock().error = Some(format!("File saved, but could not save history: {e}"));
        }
        Ok(Phase::Complete)
    }
}

async fn verify(
    file: Arc<File>,
    digest: [u8; 32],
    verifier: Option<torrent::Verifier>,
) -> Result<()> {
    let verify = async {
        if let Some(verifier) = verifier {
            verifier.finish(digest).await
        } else {
            torrent::verify(file.clone(), digest).await
        }
    };
    let sync = async {
        let file = file.clone();
        tokio::task::spawn_blocking(move || file.sync_all()).await??;
        anyhow::Ok(())
    };
    tokio::try_join!(verify, sync)?;
    Ok(())
}

async fn read_skip(rx: &mut RecvStream, meta: &Torrent) -> Result<(Vec<u8>, u32)> {
    let flags = rx.read_u32().await?;
    let mask = REQUEST_GRANTS | REQUEST_NODES | REQUEST_NEARBY | REQUEST_STANDBY | REQUEST_GROUP;
    let n = (flags & !mask) as usize;
    ensure!(
        n == 0 || n == (meta.piece_count() as usize).div_ceil(8),
        "Bad resume map"
    );
    let mut bits = vec![0; n];
    rx.read_exact(&mut bits).await?;
    Ok((bits, flags & mask))
}

pub(super) async fn read_manifest(
    rx: &mut RecvStream,
    max: usize,
    size: u64,
) -> Result<(usize, [u8; 32], Torrent)> {
    let count = usize::from(rx.read_u8().await?);
    ensure!((1..=max).contains(&count), "Invalid worker count");
    let mut digest = [0; 32];
    rx.read_exact(&mut digest).await?;
    let n = rx.read_u32().await? as usize;
    let bound = size.div_ceil(torrent::PIECE_LEN as u64) as usize * 20 + 512;
    ensure!(
        n <= bound.min(torrent::MAX_TORRENT_SIZE),
        "Manifest too large"
    );
    let mut buf = vec![0; n];
    rx.read_exact(&mut buf).await?;
    let torrent = Torrent::parse(&buf)?;
    Ok((count, digest, torrent))
}

pub(super) async fn acknowledge(tx: &mut SendStream) {
    if tx.write_u8(COMMITTED).await.is_ok() && tx.finish().is_ok() {
        let _ = tx.stopped().await;
    }
}
