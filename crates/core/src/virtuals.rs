use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::future::try_join_all;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use parcel_network::{
    bulk::{self, Lane},
    helpers,
};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

use crate::{
    Job, NetworkMode, Service,
    tuning::{COUNTS, Tuning},
};

const MAX: usize = 32;
const PROBE: u8 = 0x40;
const SHARED: u8 = 0x40;
const TLS: u8 = 0x80;
const LAN: &str = "wifi-tls";
const APPLE: &str = "apple-direct-tls";
const LOCAL_QUIC: &str = "local-quic";
const WAN_QUIC: &str = "public-quic";

pub(super) struct Pool {
    slots: Arc<Semaphore>,
    fixed: Mutex<Option<(usize, bool)>>,
    tuning: Tuning,
}

pub(super) struct Links {
    pub lanes: Vec<Lane>,
    pub extra: Vec<helpers::Helper>,
    pub route: &'static str,
    pub count: usize,
    key: &'static str,
    _slots: Option<OwnedSemaphorePermit>,
}

impl Service {
    pub fn set_virtual_helpers(&self, count: usize) -> Result<()> {
        self.0.virtuals.fixed(count, false)
    }

    pub fn set_virtual_lanes(&self, count: usize) -> Result<()> {
        self.0.virtuals.fixed(count, true)
    }

    pub fn automatic_helpers(&self) {
        *self.0.virtuals.fixed.lock() = None;
    }
}

impl Pool {
    pub fn apple_preference(&self, peer: &str) -> Option<usize> {
        self.tuning
            .calibrated(peer, APPLE)
            .then(|| self.tuning.pick(peer, APPLE, MAX, 4))
    }

    pub fn save_apple(&self, peer: &str, rates: [u64; 6]) -> Result<usize> {
        self.tuning.series(peer, APPLE, rates)
    }

    pub fn new(state: &Path) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX)),
            fixed: Mutex::new(None),
            tuning: Tuning::open(state),
        }
    }

    fn fixed(&self, count: usize, tls: bool) -> Result<()> {
        ensure!(COUNTS.contains(&count), "Use 1, 2, 4, 8, 16 or 32 helpers");
        *self.fixed.lock() = Some((count, tls));
        Ok(())
    }

    pub fn enabled(&self, mode: NetworkMode, size: u64) -> bool {
        mode != NetworkMode::InternetOnly && size >= (128 << 20)
    }

    pub fn reserve(&self, conn: &Connection) -> Option<OwnedSemaphorePermit> {
        self.reserve_for(conn, 1)
    }

    pub fn reserve_for(
        &self,
        conn: &Connection,
        recipients: usize,
    ) -> Option<OwnedSemaphorePermit> {
        if !conn.paths().iter().any(|p| p.is_selected() && p.is_ip()) {
            return None;
        }
        self.take_slots(recipients)
    }

    fn take_slots(&self, recipients: usize) -> Option<OwnedSemaphorePermit> {
        let share = MAX / recipients.max(1);
        COUNTS
            .into_iter()
            .rev()
            .filter(|&n| n <= share)
            .find_map(|n| self.slots.clone().try_acquire_many_owned(n as u32).ok())
    }

    pub fn observe(&self, job: &Job, key: &str) {
        if self.fixed.lock().is_some() {
            return;
        }
        let t = job.snapshot();
        if t.sources == 1 && t.resumed_bytes == 0 && COUNTS.contains(&t.virtual_helpers) {
            self.tuning.observe(
                &t.peer_id,
                key,
                t.virtual_helpers,
                t.size,
                Duration::from_millis(t.elapsed_ms.unwrap_or_default()),
            );
        }
    }

    pub async fn connect(
        &self,
        endpoint: &iroh::Endpoint,
        conn: &Connection,
        tx: &mut SendStream,
        rx: &mut RecvStream,
        options: Options,
    ) -> Result<Links> {
        let Options {
            incoming,
            size,
            bulk,
            direct,
            mut slots,
            mut shared,
            alternate,
        } = options;
        let peer = conn.remote_id().to_string();
        let local = bulk::on_lan(conn);
        let quic_key = if local { LOCAL_QUIC } else { WAN_QUIC };
        let fixed = *self.fixed.lock();
        let cap = slots.as_ref().map_or(1, OwnedSemaphorePermit::num_permits);
        let (count, tls, probe) = if incoming {
            tx.write_u8(
                cap as u8
                    | if alternate.is_some() { 0x80 } else { 0 }
                    | if shared { SHARED } else { 0 },
            )
            .await?;
            let flags = rx.read_u8().await?;
            let count = (flags & !(TLS | PROBE)) as usize;
            ensure!(
                COUNTS.contains(&count) && count <= cap,
                "Invalid helper count"
            );
            ensure!(flags & TLS == 0 || bulk, "Unexpected TLS helpers");
            ensure!(
                flags & PROBE == 0 || (count == MAX && flags & TLS != 0 && size >= 512 << 20),
                "Unexpected calibration"
            );
            (count, flags & TLS != 0, flags & PROBE != 0)
        } else {
            let remote = rx.read_u8().await?;
            let early = remote & 0x80 != 0;
            ensure!(!early || direct, "Unexpected direct candidate");
            ensure!(
                shared || remote & SHARED == 0,
                "Unexpected shared helper support"
            );
            shared = remote & SHARED != 0;
            let remote = usize::from(remote & 0x3f);
            ensure!(COUNTS.contains(&remote), "Invalid helper capacity");
            let cap = cap.min(remote);
            let cap = if direct && !early { cap.min(4) } else { cap };
            let tls = local && bulk && fixed.is_none_or(|(_, lan)| lan);
            let preferred = if direct && self.tuning.latest(&peer, APPLE, LAN) {
                APPLE
            } else {
                LAN
            };
            let calibrated = alternate
                .as_ref()
                .and_then(bulk::Candidate::calibrated_count);
            let apple = negotiated_apple_count(calibrated, tls && early, cap);
            let probe = tls
                && apple.is_none()
                && fixed.is_none()
                && cap == MAX
                && size >= 512 << 20
                && !self.tuning.calibrated(&peer, preferred);
            let count = if direct && !early && fixed.is_none() {
                cap
            } else if let Some((n, _)) = fixed {
                n.min(cap)
            } else if let Some(count) = apple {
                count
            } else if probe {
                MAX
            } else {
                let key = if tls { preferred } else { quic_key };
                let initial = if shared && !tls {
                    8
                } else {
                    self.tuning.initial(tls, cap)
                };
                self.tuning.pick(&peer, key, cap, initial)
            };
            tx.write_u8(count as u8 | if tls { TLS } else { 0 } | if probe { PROBE } else { 0 })
                .await?;
            (count, tls, probe)
        };
        let (mut lanes, mut route) = if tls {
            let alternate =
                alternate.or_else(|| direct.then(|| bulk::start_direct(conn, incoming, count)));
            bulk::negotiate_many(conn, tx, rx, incoming, count, alternate).await?
        } else {
            (vec![], "QUIC")
        };
        if probe && lanes.len() == MAX {
            let test = timeout(Duration::from_secs(6), calibrate(&mut lanes, incoming)).await;
            let rates = test.ok().and_then(Result::ok);
            tx.write_u8(u8::from(rates.is_some())).await?;
            let other = rx.read_u8().await?;
            if let Some(rates) = rates.filter(|_| other == 1) {
                let winner = if incoming {
                    rx.read_u8().await? as usize
                } else {
                    let n = self
                        .tuning
                        .benchmark(&peer, tls_key(route), rates)
                        .unwrap_or_else(|_| fastest(rates));
                    if std::env::var_os("PARCEL_TIMINGS").is_some() {
                        eprintln!(
                            "{route} calibration, bytes/s for {COUNTS:?} = {rates:?}, selected {n}"
                        );
                    }
                    tx.write_u8(n as u8).await?;
                    n
                };
                ensure!(COUNTS.contains(&winner), "Invalid selected helper count");
                lanes.truncate(winner);
            } else {
                lanes.clear();
                route = "QUIC";
            }
        }
        if tls && count > 4 && lanes.is_empty() {
            let alternate = direct.then(|| bulk::start_direct(conn, incoming, 4));
            (lanes, route) = bulk::negotiate(conn, tx, rx, incoming, 4, alternate).await?;
        }
        let (extra, key, actual) = if lanes.is_empty() {
            let n = if tls { 1 } else { count };
            let extra = if n > 1 && shared {
                shared_links(endpoint, conn, tx, rx, incoming, n).await?
            } else if n > 1 {
                helpers::negotiate(conn, tx, rx, incoming, n - 1).await?
            } else {
                Vec::new()
            };
            let actual = if shared { n } else { 1 + extra.len() };
            (extra, quic_key, actual)
        } else {
            (vec![], tls_key(route), lanes.len())
        };
        ensure!(actual <= cap, "Too many active helpers");
        if let Some(s) = &mut slots {
            drop(s.split(cap - actual));
        }
        Ok(Links {
            lanes,
            extra,
            count: actual,
            route,
            key,
            _slots: slots,
        })
    }
}

pub(super) async fn shared_links(
    endpoint: &iroh::Endpoint,
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    count: usize,
) -> Result<Vec<helpers::Helper>> {
    let mut links = Vec::new();
    for _ in 0..2 {
        let missing = count - 1 - links.len();
        if missing == 0 {
            break;
        }
        links.extend(helpers::shared::negotiate(endpoint, conn, tx, rx, incoming, missing).await?);
    }
    Ok(links)
}

pub(super) struct Options {
    pub shared: bool,
    pub incoming: bool,
    pub size: u64,
    pub bulk: bool,
    pub direct: bool,
    pub alternate: Option<bulk::Candidate>,
    pub slots: Option<OwnedSemaphorePermit>,
}

impl Links {
    pub fn key(&self) -> &'static str {
        self.key
    }
}

fn negotiated_apple_count(calibrated: Option<usize>, early_tls: bool, cap: usize) -> Option<usize> {
    calibrated.filter(|count| early_tls && *count <= cap && COUNTS.contains(count))
}

fn tls_key(route: &str) -> &'static str {
    if route == "Apple direct TLS" {
        APPLE
    } else {
        LAN
    }
}

fn fastest(rates: [u64; 6]) -> usize {
    COUNTS
        .into_iter()
        .zip(rates)
        .rev()
        .max_by_key(|&(_, rate)| rate)
        .unwrap()
        .0
}

// TCP accept order can differ from connect order. Tag each authenticated lane before sampling subsets.
async fn calibrate(lanes: &mut [Lane], incoming: bool) -> Result<[u64; 6]> {
    ensure!(lanes.len() == MAX, "Incomplete calibration set");
    let mut ids = try_join_all(lanes.iter_mut().enumerate().map(|(i, lane)| async move {
        if incoming {
            return anyhow::Ok(lane.read_u8().await? as usize);
        }
        lane.write_u8(i as u8).await?;
        lane.flush().await?;
        Ok(i)
    }))
    .await?;
    for i in 0..MAX {
        let at = ids.iter().position(|&id| id == i).context("Missing lane")?;
        lanes.swap(i, at);
        ids.swap(i, at);
    }
    let budget = Instant::now();
    let mut elapsed = [Duration::ZERO; 6];
    let mut rounds = [0u64; 6];
    let mut buffers = vec![vec![0u8; 64 << 10]; MAX];
    for idx in (0..6).chain((0..6).rev()) {
        let n = COUNTS[idx];
        let start = Instant::now();
        try_join_all(
            lanes[..n]
                .iter_mut()
                .zip(&mut buffers)
                .map(|(lane, block)| async move {
                    if incoming {
                        for _ in 0..64 / n {
                            lane.read_exact(block).await?;
                        }
                        lane.write_u8(1).await?;
                        lane.flush().await?;
                    } else {
                        for _ in 0..64 / n {
                            lane.write_all(block).await?;
                        }
                        lane.flush().await?;
                        ensure!(lane.read_u8().await? == 1, "Invalid probe acknowledgement");
                    }
                    anyhow::Ok(())
                }),
        )
        .await?;
        elapsed[idx] += start.elapsed();
        rounds[idx] += 1;
        let done = if incoming {
            lanes[0].read_u8().await? != 0
        } else {
            let done = budget.elapsed() > Duration::from_millis(1750);
            lanes[0].write_u8(u8::from(done)).await?;
            lanes[0].flush().await?;
            done
        };
        if done {
            break;
        }
    }
    Ok(std::array::from_fn(|i| {
        ((u128::from(rounds[i]) << 22) * 1_000_000_000 / elapsed[i].as_nanos().max(1)) as u64
    }))
}

#[cfg(test)]
mod tests;
