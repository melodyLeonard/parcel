use std::{
    collections::BTreeSet,
    fs::File,
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, future::try_join_all, stream::FuturesUnordered};
use iroh::{TransportAddr, endpoint::Connection};
use pangolin::{ExitReason, Node, Pid};
use parcel_network::bulk::Lane;
use parcel_torrent::{self as wire, Torrent};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
};

use crate::{
    Job, Phase, QuicPathStats,
    activity::Activity,
    pacing::Pacing,
    swarm::{BATCH, Helper, Live, LivePeer, MAX_HELPERS},
};
use parking_lot::Mutex;

const RELAY: &str = "Relay QUIC";
const STALL: Duration = Duration::from_secs(90);
pub const LIMIT: usize = if cfg!(any(target_os = "ios", target_os = "android")) {
    6
} else {
    16
};

pub fn capacity() -> usize {
    let cpus = std::thread::available_parallelism().map_or(2, usize::from);
    (cpus * 2).clamp(2, LIMIT)
}

pub fn reserve(pool: &Arc<Semaphore>, size: u64, max: usize) -> Result<OwnedSemaphorePermit> {
    let pieces = size.div_ceil(wire::PIECE_LEN as u64).max(1) as usize;
    (1..=max.min(pieces).min(capacity()))
        .rev()
        .find_map(|n| pool.clone().try_acquire_many_owned(n as u32).ok())
        .context("All transfer workers are busy")
}

struct Processes(Vec<(Node, Pid)>);

impl Drop for Processes {
    fn drop(&mut self) {
        for (node, pid) in self.0.drain(..) {
            node.exit(pid, ExitReason::Kill);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Primary,
    Helper,
    Repair,
}

struct Pending<'a> {
    total: &'a AtomicU64,
    bytes: u64,
}

impl Pending<'_> {
    fn add(&mut self, bytes: u64) {
        self.bytes += bytes;
        self.total.fetch_add(bytes, Ordering::Relaxed);
    }

    fn release(&mut self, bytes: u64) {
        self.bytes -= bytes;
        self.total.fetch_sub(bytes, Ordering::Relaxed);
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.release(self.bytes);
        }
    }
}

struct Work {
    peer_id: [u8; 20],
    single: bool,
    virtual_nodes: bool,
    rotated: bool,
    live: Option<Arc<Live>>,
    request_window: usize,
    private_relay: bool,
    job: Arc<Job>,
    conn: Connection,
    file: Arc<File>,
    torrent: Torrent,
    next: AtomicU32,
    skip: Vec<u8>,
    outstanding: Mutex<BTreeSet<u32>>,
    primary_done: tokio_util::sync::CancellationToken,
    verifier: Option<wire::Verifier>,
}

impl Work {
    fn progress<'a>(
        &'a self,
        role: Role,
        download: Option<&'a Mutex<Pacing>>,
    ) -> impl FnMut(wire::Progress) -> Result<()> + 'a {
        let mut pending = Pending {
            total: &self.job.in_flight,
            bytes: 0,
        };
        let mut contributed = false;
        let mut first = true;
        move |event| {
            let index = match event {
                wire::Progress::Block(bytes) => {
                    if first {
                        self.job.mark_block();
                        first = false;
                    }
                    pending.add(bytes as u64);
                    return Ok(());
                }
                wire::Progress::Verified(index) => index,
            };
            let size = self.torrent.piece_len(index)?;
            if let Some(pacing) = download {
                pacing.lock().record(size);
                if role == Role::Helper || self.virtual_nodes {
                    ensure!(
                        self.outstanding.lock().remove(&index),
                        "Unassigned helper piece"
                    );
                }
                if let Some(verifier) = &self.verifier {
                    verifier.written(index);
                }
                if role != Role::Repair
                    && let Some(live) = &self.live
                {
                    live.published(index);
                }
            }
            let mut info = self.job.info.lock();
            ensure!(
                info.bytes + size as u64 <= info.size,
                "Excess piece requests"
            );
            pending.release(size as u64);
            info.bytes += size as u64;
            if info.bytes == info.size {
                self.job.mark_block();
            }
            if role == Role::Helper {
                if !contributed {
                    info.sources += 1;
                    info.route = "Mixed paths";
                    contributed = true;
                }
                info.helper_bytes += size as u64;
            }
            if role == Role::Repair && matches!(info.route, "LAN TLS" | "Apple direct TLS") {
                info.route = "Mixed paths";
            }
            Ok(())
        }
    }

    async fn transfer(
        &self,
        incoming: bool,
        lane: Option<Lane>,
        link: &Connection,
        recoverable: bool,
    ) -> Result<()> {
        let activity = Activity::new();
        let buffered =
            (!incoming && lane.is_none() && (self.single || self.virtual_nodes)).then_some(link);
        self.job
            .control
            .run_lane(
                &activity,
                if recoverable {
                    Duration::from_secs(10)
                } else {
                    STALL
                },
                buffered,
                async {
                    if let Some(lane) = lane {
                        let (rx, tx) = tokio::io::split(lane);
                        if incoming {
                            self.download(activity.observe(rx), activity.observe(tx), link)
                                .await
                        } else {
                            self.upload(activity.observe(rx), activity.observe(tx))
                                .await
                        }
                    } else if incoming {
                        let (tx, rx) = link.open_bi().await?;
                        self.download(activity.observe(rx), activity.observe(tx), link)
                            .await
                    } else {
                        let (tx, rx) = link.accept_bi().await?;
                        self.upload(activity.observe(rx), activity.observe(tx))
                            .await
                    }
                },
            )
            .await
    }

    async fn download(
        &self,
        rx: impl AsyncRead + Unpin,
        mut tx: impl AsyncWrite + Unpin,
        link: &Connection,
    ) -> Result<()> {
        let mut rx = BufReader::with_capacity(128 << 10, rx);
        wire::download_handshake(&mut rx, &mut tx, &self.torrent, self.peer_id).await?;
        let indices = std::iter::from_fn(|| self.next_piece()).inspect(|i| {
            if self.virtual_nodes {
                self.outstanding.lock().insert(*i);
            }
        });
        self.pull(&mut rx, &mut tx, indices, link, Role::Primary)
            .await?;
        tx.shutdown().await?;
        self.expect_eof(&mut rx).await
    }

    fn next_piece(&self) -> Option<u32> {
        loop {
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            if index >= self.torrent.piece_count() {
                return None;
            }
            let index = self
                .live
                .as_ref()
                .map_or(index, |live| live.rotate(index, self.torrent.piece_count()));
            if self.claim(index) {
                return Some(index);
            }
        }
    }

    fn claim(&self, index: u32) -> bool {
        !has(&self.skip, index) && self.live.as_ref().is_none_or(|live| live.claim(index))
    }

    async fn pull(
        &self,
        rx: &mut (impl AsyncRead + Unpin),
        tx: &mut (impl AsyncWrite + Unpin),
        indices: impl Iterator<Item = u32>,
        conn: &Connection,
        role: Role,
    ) -> Result<()> {
        let limit = if role == Role::Helper {
            8
        } else {
            self.request_window
        };
        let pacing = Mutex::new(Pacing::new(limit));
        wire::request_pieces_with_progress(
            rx,
            tx,
            &self.torrent,
            self.file.clone(),
            indices,
            || {
                if limit <= 2 {
                    return limit;
                }
                let paths = conn.paths();
                if let Some(path) = paths.iter().find(|p| p.is_selected()) {
                    pacing.lock().window(
                        path.stats().rtt,
                        path.remote_addr().is_relay(),
                        self.private_relay,
                    )
                } else {
                    1
                }
            },
            self.progress(role, Some(&pacing)),
        )
        .await
    }

    async fn download_helper(&self, helper: Helper, first: u32) {
        let Helper {
            conn,
            tx,
            rx,
            permit: _permit,
        } = helper;
        let activity = Activity::new();
        let task = async {
            let mut rx = BufReader::with_capacity(128 << 10, activity.observe(rx));
            let mut tx = activity.observe(tx);
            let indices = std::iter::once(first)
                .chain(std::iter::from_fn(|| self.next_piece()))
                .inspect(|i| {
                    self.outstanding.lock().insert(*i);
                });
            self.pull(&mut rx, &mut tx, indices, &conn, Role::Helper)
                .await?;
            tx.shutdown().await?;
            self.expect_eof(&mut rx).await
        };
        // Unconfirmed indices stay in the repair set if a helper stalls or leaves.
        let drain = async {
            self.primary_done.cancelled().await;
            let (bytes, missing) = {
                let info = self.job.info.lock();
                (
                    info.bytes
                        .saturating_sub(info.resumed_bytes + info.helper_bytes),
                    info.size.saturating_sub(info.bytes),
                )
            };
            let elapsed = self.job.elapsed_ms().unwrap_or(0);
            let budget = elapsed.saturating_mul(missing) / bytes.max(1);
            tokio::time::sleep(Duration::from_millis(budget.clamp(750, 6000))).await;
        };
        let _ = self
            .job
            .control
            .run_lane(&activity, Duration::from_secs(6), None, async {
                tokio::select! {
                    result = task => result,
                    _ = drain => Ok(()),
                }
            })
            .await;
        conn.close(0u32.into(), b"finished");
    }

    async fn receive_live(&self, link: &Connection, activity: &Activity) -> Result<()> {
        let (tx, rx) = link.accept_bi().await?;
        let mut rx = BufReader::with_capacity(128 << 10, activity.observe(rx));
        let mut tx = activity.observe(tx);
        let pacing = Mutex::new(Pacing::new(2));
        let mut progress = self.progress(Role::Helper, Some(&pacing));
        let mut remaining = self.torrent.piece_count() as usize;
        loop {
            let count = usize::from(rx.read_u8().await?);
            ensure!(
                (1..=BATCH.min(remaining)).contains(&count),
                "Invalid peer availability"
            );
            remaining -= count;
            let mut batch = Vec::with_capacity(count);
            for _ in 0..count {
                let index = rx.read_u32().await?;
                self.torrent.piece_len(index)?;
                batch.push(index);
            }
            batch.sort_unstable();
            let indices = batch.into_iter().filter(|&i| self.claim(i)).inspect(|i| {
                self.outstanding.lock().insert(*i);
            });
            wire::request_pieces_with_progress(
                &mut rx,
                &mut tx,
                &self.torrent,
                self.file.clone(),
                indices,
                || 2,
                &mut progress,
            )
            .await?;
        }
    }

    async fn exchange(&self, live: &Live, peer: LivePeer) -> Result<()> {
        let activity = Activity::new();
        self.job
            .control
            .run_lane(&activity, Duration::from_secs(12), None, async {
                tokio::try_join!(
                    live.publish(&peer.conn, &self.torrent, self.file.clone(), &activity),
                    self.receive_live(&peer.conn, &activity)
                )?;
                Ok(())
            })
            .await
    }

    async fn share_live(&self) {
        let Some(live) = &self.live else { return };
        let mut peers = live.peers();
        let mut transfers = FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = self.primary_done.cancelled() => break,
                Some(peer) = peers.recv() => transfers.push(self.exchange(live, peer)),
                Some(_) = transfers.next(), if !transfers.is_empty() => {}
            }
        }
        if transfers.is_empty() || self.outstanding.lock().is_empty() {
            return;
        }
        // Let already requested pieces finish before repairing them from the sender.
        let drain = async {
            while !self.outstanding.lock().is_empty() && !transfers.is_empty() {
                tokio::select! {
                    _ = transfers.next() => {}
                    _ = tokio::time::sleep(Duration::from_millis(15)) => {}
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(700), drain).await;
    }

    async fn repair(&self, incoming: bool) -> Result<()> {
        let activity = Activity::new();
        self.job
            .control
            .run_lane(&activity, STALL, Some(&self.conn), async {
                if incoming {
                    let (tx, rx) = self.conn.open_bi().await?;
                    let mut tx = activity.observe(tx);
                    let mut rx = BufReader::with_capacity(128 << 10, activity.observe(rx));
                    let count = self.job.info.lock().sources - 1;
                    tx.write_u8(count as u8).await?;
                    let mut missing = std::mem::take(&mut *self.outstanding.lock());
                    if self.live.is_some() {
                        missing.extend(std::iter::from_fn(|| self.next_piece()));
                    }
                    let indices = missing
                        .into_iter()
                        .chain(std::iter::from_fn(|| self.next_piece()))
                        .inspect(|i| {
                            if self.virtual_nodes {
                                self.outstanding.lock().insert(*i);
                            }
                        });
                    self.pull(&mut rx, &mut tx, indices, &self.conn, Role::Repair)
                        .await?;
                    tx.shutdown().await?;
                    self.expect_eof(&mut rx).await
                } else {
                    let (tx, rx) = self.conn.accept_bi().await?;
                    let mut tx = BufWriter::with_capacity(128 << 10, activity.observe(tx));
                    let mut rx = BufReader::new(activity.observe(rx));
                    let count = usize::from(rx.read_u8().await?);
                    ensure!(count <= MAX_HELPERS, "Invalid helper count");
                    self.job.info.lock().sources = 1 + count;
                    wire::serve_requests_with_progress(
                        &mut rx,
                        &mut tx,
                        &self.torrent,
                        self.file.clone(),
                        wire::MAX_WINDOW,
                        self.progress(Role::Repair, None),
                    )
                    .await?;
                    self.expect_eof(&mut rx).await?;
                    tx.shutdown().await?;
                    Ok(())
                }
            })
            .await
    }

    async fn expect_eof(&self, rx: &mut (impl AsyncRead + Unpin)) -> Result<()> {
        ensure!(rx.read(&mut [0]).await? == 0, "Unexpected peer data");
        Ok(())
    }

    async fn upload(&self, rx: impl AsyncRead + Unpin, tx: impl AsyncWrite + Unpin) -> Result<()> {
        let mut tx = BufWriter::with_capacity(128 << 10, tx);
        let mut rx = BufReader::new(rx);
        wire::upload_handshake(&mut rx, &mut tx, &self.torrent, self.peer_id).await?;
        let progress = self.progress(Role::Primary, None);
        if self.rotated {
            wire::serve_rotated(
                &mut rx,
                &mut tx,
                &self.torrent,
                self.file.clone(),
                wire::MAX_WINDOW,
                progress,
            )
            .await?;
        } else {
            wire::serve_requests_with_progress(
                &mut rx,
                &mut tx,
                &self.torrent,
                self.file.clone(),
                wire::MAX_WINDOW,
                progress,
            )
            .await?;
        }
        self.expect_eof(&mut rx).await?;
        tx.shutdown().await?;
        Ok(())
    }
}

fn has(bits: &[u8], index: u32) -> bool {
    bits.get(index as usize / 8)
        .is_some_and(|b| b & (1 << (index % 8)) != 0)
}

fn direct_route(ip: IpAddr) -> &'static str {
    let local = match ip.to_canonical() {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]))
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    };
    if local {
        "Direct QUIC (local IP)"
    } else {
        "Direct QUIC (public IP)"
    }
}

pub(super) fn selected_path(job: &Job, conn: &Connection) {
    let paths = conn.paths();
    let Some(path) = paths.iter().find(|p| p.is_selected()) else {
        return;
    };
    let route = match path.remote_addr() {
        TransportAddr::Ip(addr) if addr.is_ipv6() && parcel_network::bulk::on_lan(conn) => {
            "Direct QUIC (local IP)"
        }
        TransportAddr::Ip(addr) => direct_route(addr.ip()),
        TransportAddr::Relay(_) => RELAY,
        _ => "QUIC",
    };
    let stats = path.stats();
    let mut info = job.info.lock();
    if info.route == "USB" {
        return;
    }
    if info.route != route
        && matches!(
            info.route,
            "Mixed paths" | "Direct QUIC (local IP)" | "Direct QUIC (public IP)" | RELAY
        )
    {
        info.route = "Mixed paths";
    } else {
        info.route = route;
    }
    info.quic_path = Some(QuicPathStats {
        sent: stats.udp_tx.bytes,
        received: stats.udp_rx.bytes,
        rtt_ms: stats.rtt.as_millis(),
        cwnd: stats.cwnd,
        congestion_events: stats.congestion_events,
        lost_packets: stats.lost_packets,
    });
}

pub struct Plan {
    pub torrent: Torrent,
    pub file: Arc<File>,
    pub count: usize,
    pub request_window: usize,
    pub private_relay: bool,
    pub skip: Vec<u8>,
    pub lanes: Vec<Lane>,
    pub links: Option<crate::virtuals::Links>,
    pub verifier: Option<wire::Verifier>,
    pub helpers: Vec<Helper>,
    pub live: Option<Arc<Live>>,
    pub assisted: bool,
}

pub async fn run(node: &Node, conn: &Connection, job: &Arc<Job>, plan: Plan) -> Result<()> {
    let Plan {
        torrent,
        file,
        count,
        request_window,
        private_relay,
        skip,
        verifier,
        mut lanes,
        links,
        helpers,
        live,
        assisted,
    } = plan;
    let quic = lanes.is_empty();
    let trial = job.info.lock().apple_trial > 0;
    ensure!(
        !trial || (!quic && lanes.len() == count && !assisted && helpers.is_empty()),
        "Expected exact Apple direct lane count"
    );
    let virtual_nodes = links.is_some() || trial;
    let count = links
        .as_ref()
        .map_or_else(|| if quic { count } else { lanes.len() }, |pool| pool.count);
    if quic {
        selected_path(job, conn);
    }
    let mut resumed = 0;
    if !skip.is_empty() {
        for index in 0..torrent.piece_count() {
            if has(&skip, index) {
                resumed += torrent.piece_len(index)? as u64;
            }
        }
    }
    let incoming = {
        let mut info = job.info.lock();
        info.workers = count;
        if quic {
            info.quic_connections = 1 + links.as_ref().map_or(0, |pool| pool.extra.len());
        }
        info.virtual_helpers = if virtual_nodes { count } else { 0 };
        info.bytes = resumed;
        info.resumed_bytes = resumed;
        info.phase = Phase::Transferring;
        info.incoming
    };
    if torrent.is_empty() {
        return Ok(());
    }
    job.mark_ready();
    let work = Arc::new(Work {
        peer_id: rand::random(),
        single: count == 1,
        virtual_nodes,
        rotated: assisted && job.info.lock().group_size > 0,
        request_window: if live.is_some() {
            request_window.min(if torrent.piece_count() <= 32 { 1 } else { 2 })
        } else if quic {
            request_window.min(wire::MAX_WINDOW.div_ceil(count).max(2))
        } else {
            request_window.min(2)
        },
        private_relay,
        job: job.clone(),
        conn: conn.clone(),
        file,
        torrent,
        live,
        next: AtomicU32::new(0),
        skip,
        outstanding: Default::default(),
        primary_done: Default::default(),
        verifier,
    });
    let mut processes = Processes(Vec::with_capacity(count));
    let mut results = Vec::with_capacity(count);
    let mut helper_tasks = Vec::new();
    for helper in helpers {
        let Some(first) = work.next_piece() else {
            break;
        };
        helper_tasks.push(work.download_helper(helper, first));
    }
    for index in 0..count {
        let (tx, rx) = oneshot::channel();
        let work = work.clone();
        let lane = lanes.pop();
        let runtime = if virtual_nodes {
            Node::with_id(index as u16 + 1)
        } else {
            node.clone()
        };
        let extra = links.as_ref().and_then(|pool| pool.extra.get(index));
        let link = extra.map_or(conn, |h| &h.conn).clone();
        let recoverable = !trial && virtual_nodes && (lane.is_some() || extra.is_some());
        let process = runtime.spawn(move |_: pangolin::Context<()>| async move {
            let result = work.transfer(incoming, lane, &link, recoverable).await;
            if recoverable && result.is_err() && std::env::var_os("PARCEL_TIMINGS").is_some() {
                eprintln!(
                    "Retrying pieces from helper {} on primary: {result:?}",
                    index + 1
                );
            }
            let _ = tx.send(if recoverable { Ok(()) } else { result });
            Ok(())
        });
        processes.0.push((runtime, process.pid()));
        results.push(async move { rx.await.context("Transfer worker stopped")? });
    }
    let tasks = async {
        let assist = async {
            tokio::join!(
                futures_util::future::join_all(helper_tasks),
                work.share_live()
            );
            anyhow::Ok(())
        };
        let main = async {
            try_join_all(results).await?;
            work.primary_done.cancel();
            anyhow::Ok(())
        };
        tokio::try_join!(main, assist)?;
        if assisted || (virtual_nodes && !trial) {
            work.repair(incoming).await?;
        }
        anyhow::Ok(())
    };
    if quic {
        let mut paths = conn.paths_stream();
        let mut sample = tokio::time::interval(Duration::from_secs(2));
        tokio::pin!(tasks);
        loop {
            tokio::select! {
                result = &mut tasks => {
                    selected_path(job, conn);
                    result?;
                    break;
                }
                Some(_) = paths.next() => selected_path(job, conn),
                _ = sample.tick() => selected_path(job, conn),
            }
        }
    } else {
        tasks.await?;
    }
    ensure!(
        (!incoming && (assisted || (virtual_nodes && !trial)))
            || job.info.lock().bytes == work.torrent.len(),
        "Incomplete file"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_lane_retracts_only_its_unverified_blocks() {
        let total = AtomicU64::new(0);
        let lane = || Pending {
            total: &total,
            bytes: 0,
        };
        let mut primary = lane();
        primary.add(16_384);
        {
            let mut helper = lane();
            helper.add(32_768);
            helper.add(19);
            helper.release(32_768);
            assert_eq!(total.load(Ordering::Relaxed), 16_384 + 19);
        }
        assert_eq!(total.load(Ordering::Relaxed), 16_384);
        primary.add(19);
        primary.release(16_384 + 19);
        drop(primary);
        assert_eq!(total.load(Ordering::Relaxed), 0);
    }
}
