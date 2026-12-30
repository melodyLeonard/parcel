use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Result, ensure};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use parcel_network::{
    Network, NetworkMode,
    bulk::{self, Lane},
};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, timeout},
};
use tokio_util::task::AbortOnDropHandle;

use crate::Service;

pub(super) const HELLO: u16 = 0xfffc;
const VERSION: u8 = 1;
const APPLE: u8 = 0x80;
const TTL: Duration = Duration::from_secs(45);
const PING: u8 = 2;
const PONG: u8 = 3;
const APPROVED: u8 = 4;

type Task<T> = AbortOnDropHandle<T>;
type LaneTask = Task<Option<Box<Lane>>>;

pub(super) struct Probe {
    started: Instant,
    connected: Arc<OnceLock<Instant>>,
    apple: Option<LaneTask>,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            connected: Default::default(),
            apple: None,
        }
    }
}

impl Probe {
    pub fn elapsed(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    pub fn ready_ms(&self) -> Option<u64> {
        self.connected
            .get()
            .map(|t| t.duration_since(self.started).as_millis() as u64)
    }
    fn start(conn: &Connection, mut tx: SendStream, mut rx: RecvStream, incoming: bool) -> Self {
        let probe = Self::default();
        let connected = probe.connected.clone();
        let conn = conn.clone();
        let apple = Task::new(tokio::spawn(async move {
            let attempt = bulk::warm_apple(&conn, &mut tx, &mut rx, incoming);
            let result = tokio::select! {
                _ = conn.closed() => None,
                r = timeout(Duration::from_secs(15),attempt) => r.ok()?.ok()?,
            };
            if result.is_some() {
                let _ = connected.set(Instant::now());
            }
            result.map(Box::new)
        }));
        Self {
            apple: Some(apple),
            ..probe
        }
    }

    pub fn probing(&self) -> bool {
        self.apple.is_some()
    }

    async fn ready(&mut self) -> Option<Box<Lane>> {
        self.apple.take()?.await.ok()?
    }

    pub async fn checked(mut self) -> Option<Lane> {
        let mut lane = self.ready().await?;
        lane.write_u8(PING).await.ok()?;
        lane.flush().await.ok()?;
        (lane.read_u8().await.ok()? == PING).then_some(*lane)
    }

    // No file bytes are sent until APPROVED arrives on the authenticated lane.
    pub async fn wait_approval(&mut self, rx: &mut RecvStream) -> Result<(u8, Option<Box<Lane>>)> {
        let direct = async {
            let mut lane = self.ready().await?;
            if lane.read_u8().await.ok()? != PING {
                return None;
            }
            lane.write_u8(PONG).await.ok()?;
            lane.flush().await.ok()?;
            if lane.read_u8().await.ok()? != APPROVED {
                return None;
            }
            Some(lane)
        };
        tokio::select! {
            Some(lane) = direct => Ok((crate::small::ACCEPT,Some(lane))),
            value = rx.read_u8() => Ok((value?,None)),
        }
    }

    pub async fn approve(&mut self) -> Result<Option<Box<Lane>>> {
        let ping = async {
            let mut lane = self.ready().await?;
            lane.write_u8(PING).await.ok()?;
            lane.flush().await.ok()?;
            (lane.read_u8().await.ok()? == PONG).then_some(lane)
        };
        let Ok(Some(mut lane)) = timeout(Duration::from_millis(320), ping).await else {
            return Ok(None);
        };
        timeout(Duration::from_secs(2), async {
            lane.write_u8(APPROVED).await?;
            lane.flush().await
        })
        .await??;
        Ok(Some(lane))
    }
}

fn can_warm(net: &Network) -> bool {
    !net.usb_only() && net.mode() != NetworkMode::InternetOnly
}

fn apple(net: &Network) -> bool {
    cfg!(target_vendor = "apple") && net.mode() == NetworkMode::Automatic
}

struct Entry {
    created: Instant,
    task: Task<Result<(Connection, Probe)>>,
}

#[derive(Default)]
pub(super) struct Pool {
    entries: Mutex<HashMap<String, Entry>>,
}

impl Pool {
    pub fn clear(&self) {
        self.entries.lock().clear();
    }
    pub fn forget(&self, id: &str) {
        self.entries.lock().remove(id);
    }
}

async fn prepare(net: Network, id: String) -> Result<(Connection, Probe)> {
    let conn = net.dial(&id).await?;
    let probe = timeout(Duration::from_secs(3), async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        let flags = VERSION | if apple(&net) { APPLE } else { 0 };
        tx.write_u16(HELLO).await?;
        tx.write_u8(flags).await?;
        let answer = rx.read_u8().await?;
        ensure!(
            answer == VERSION || answer == flags,
            "Unknown warm protocol"
        );
        anyhow::Ok(if answer & APPLE != 0 {
            Probe::start(&conn, tx, rx, false)
        } else {
            Probe::default()
        })
    })
    .await??;
    Ok((conn, probe))
}

impl Service {
    pub fn warm_peer(&self, peer: &str) {
        let net = self.network();
        if !can_warm(net) || !net.peers().iter().any(|p| p.id == peer) {
            return;
        }
        let mut entries = self.0.warm.entries.lock();
        if entries.contains_key(peer) || entries.len() >= crate::MAX_RECIPIENTS {
            return;
        }
        let created = Instant::now();
        let id = peer.to_owned();
        let task = Task::new(tokio::spawn(prepare(net.clone(), id.clone())));
        entries.insert(id.clone(), Entry { created, task });
        let inner = std::sync::Arc::downgrade(&self.0);
        tokio::spawn(async move {
            tokio::time::sleep_until(created + TTL).await;
            if let Some(inner) = inner.upgrade() {
                let mut entries = inner.warm.entries.lock();
                if entries.get(&id).is_some_and(|e| e.created == created) {
                    entries.remove(&id);
                }
            }
        });
    }

    pub(super) async fn connect_for_offer(
        &self,
        id: &str,
        trial: bool,
    ) -> Result<(Connection, Option<Probe>)> {
        if !trial && can_warm(self.network()) {
            let entry = self.0.warm.entries.lock().remove(id);
            if let Some(entry) = entry
                && entry.created.elapsed() < TTL
                && let Ok(Ok(Ok((conn, probe)))) = timeout(Duration::from_secs(6), entry.task).await
                && conn.close_reason().is_none()
            {
                return Ok((conn, Some(probe)));
            }
        }
        Ok((self.network().dial(id).await?, None))
    }

    pub(super) async fn accept_warm(
        &self,
        conn: &Connection,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) -> Result<(SendStream, RecvStream, u16, Probe)> {
        ensure!(can_warm(self.network()), "Warm sessions disabled");
        let _slot = self.0.waiting_warm.try_acquire()?;
        let flags = timeout(Duration::from_secs(3), rx.read_u8()).await??;
        ensure!(flags & !APPLE == VERSION, "Unknown warm protocol");
        let use_apple = flags & APPLE != 0 && apple(self.network());
        tx.write_u8(if use_apple { flags } else { VERSION }).await?;
        let probe = if use_apple {
            Probe::start(conn, tx, rx, true)
        } else {
            Probe::default()
        };
        let (tx, mut rx) = timeout(TTL + Duration::from_secs(12), conn.accept_bi()).await??;
        let n = timeout(Duration::from_secs(3), rx.read_u16()).await??;
        ensure!((1..=2048).contains(&n), "Invalid warmed offer");
        Ok((tx, rx, n, probe))
    }
}

pub(super) async fn nearby(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    count: usize,
    warm: Option<Probe>,
) -> Result<Vec<Lane>> {
    let lanes = bulk::nearby(conn, tx, rx, incoming, count).await?;
    let Some(probe) = warm else {
        return Ok(lanes);
    };
    if !lanes.is_empty() || !probe.probing() {
        return Ok(lanes);
    }
    let lane = timeout(Duration::from_millis(400), probe.checked())
        .await
        .ok()
        .flatten();
    tx.write_u8(u8::from(lane.is_some())).await?;
    if rx.read_u8().await? == 1 {
        return Ok(lane.into_iter().collect());
    }
    Ok(vec![])
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use tempfile::tempdir;

    #[tokio::test]
    async fn authenticated_warm_lane_carries_approval_and_stale_lane_falls_back() -> Result<()> {
        let root = tempdir()?;
        let a = Network::loopback(&root.path().join("a"), "Sender").await?;
        let b = Network::loopback(&root.path().join("b"), "Receiver").await?;
        let peer = a.add(&b.invite())?;
        let (client, server) = tokio::try_join!(a.dial(&peer.id), async {
            Ok(b.endpoint.accept().await.context("closed")?.await?)
        })?;
        let (mut tx, mut rx) = client.open_bi().await?;
        tx.write_u8(1).await?;
        let (mut back, mut data) = server.accept_bi().await?;
        assert_eq!(data.read_u8().await?, 1);
        let pair = |lane: Lane| Probe {
            apple: Some(Task::new(tokio::spawn(async move { Some(Box::new(lane)) }))),
            ..Probe::default()
        };
        let ((mut send, _), (mut recv, _)) = tokio::try_join!(
            bulk::negotiate(&client, &mut tx, &mut rx, false, 2, None),
            bulk::negotiate(&server, &mut back, &mut data, true, 2, None)
        )?;
        let mut sender = pair(send.pop().context("lost sender lane")?);
        let mut receiver = pair(recv.pop().context("lost receiver lane")?);
        let ((code, sent), received) = timeout(Duration::from_secs(3), async {
            tokio::try_join!(sender.wait_approval(&mut rx), receiver.approve())
        })
        .await??;
        assert_eq!(code, crate::small::ACCEPT);
        let mut sent = sent.context("no send lane")?;
        let mut received = received.context("no receive lane")?;
        sent.write_all(b"payload").await?;
        sent.flush().await?;
        let mut content = [0; 7];
        received.read_exact(&mut content).await?;
        assert_eq!(&content, b"payload");

        let (a_probe, b_probe) = (pair(*sent), pair(*received));
        let (sender, receiver) = timeout(Duration::from_secs(1), async {
            tokio::join!(a_probe.checked(), b_probe.checked())
        })
        .await?;
        assert!(sender.is_some() && receiver.is_some());
        let mut stale = pair(recv.pop().context("missing second lane")?);
        let _silent = send.pop().unwrap();
        assert!(stale.approve().await?.is_none());
        let mut pending = Probe {
            apple: Some(Task::new(tokio::spawn(std::future::pending()))),
            ..Probe::default()
        };
        back.write_u8(crate::small::ACCEPT).await?;
        let (code, direct) =
            timeout(Duration::from_secs(1), pending.wait_approval(&mut rx)).await??;
        assert!(direct.is_none());
        assert_eq!(code, crate::small::ACCEPT);
        tokio::join!(a.close(), b.close());
        Ok(())
    }
}
