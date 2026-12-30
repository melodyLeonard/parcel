use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::future::join_all;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, TransportAddr,
    endpoint::{ConnectOptions, Connection, RecvStream, SendStream},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    task::JoinHandle,
    time::timeout,
};

use super::{Helper, MAX_HELPERS, SETUP, quic, route};
use crate::ALPN;

pub const MARKER: u16 = 0xfffe;
pub const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(4);

type Ticket = [u8; 32];

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
static PENDING: LazyLock<Mutex<HashMap<Ticket, Pending>>> = LazyLock::new(Mutex::default);

struct Pending {
    peer: EndpointId,
    remote: SocketAddr,
    slots: Vec<Option<Helper>>,
}

struct Registration(Ticket);

impl Registration {
    fn reserve(token: Ticket, peer: EndpointId, remote: SocketAddr, count: usize) -> Option<Self> {
        let mut pending = PENDING.lock().unwrap();
        if pending.len() >= MAX_HELPERS || pending.contains_key(&token) {
            return None;
        }
        pending.insert(
            token,
            Pending {
                peer,
                remote,
                slots: (0..count).map(|_| None).collect(),
            },
        );
        Some(Self(token))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        PENDING.lock().unwrap().remove(&self.0);
    }
}

pub(super) struct PathGuard(JoinHandle<()>);

impl Drop for PathGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn ticket(conn: &Connection, stream: u64, sequence: u64) -> Result<Ticket> {
    let mut context = [0; 16];
    context[..8].copy_from_slice(&stream.to_be_bytes());
    context[8..].copy_from_slice(&sequence.to_be_bytes());
    let mut token = [0; 32];
    conn.export_keying_material(&mut token, b"EXPORTER-parcel-shared-helper-v1", &context)
        .ok()
        .context("Cannot bind helper to transfer")?;
    Ok(token)
}

fn direct(conn: &Connection, remote: SocketAddr) -> bool {
    conn.close_reason().is_none()
        && conn
            .paths()
            .iter()
            .any(|path| path.is_selected() && path.remote_addr() == &TransportAddr::Ip(remote))
}

fn helper(conn: Connection, remote: SocketAddr) -> Helper {
    let watch = conn.clone();
    let guard = tokio::spawn(async move {
        if watch
            .paths_stream()
            .wait_any(|path| path.is_selected() && path.remote_addr() != &TransportAddr::Ip(remote))
            .await
            .is_some()
        {
            watch.close(1u32.into(), b"helper route changed");
        }
    });
    Helper {
        conn,
        _socket: None,
        _guard: Some(PathGuard(guard)),
    }
}

// The caller has consumed MARKER from the first bidirectional stream.
pub async fn accept(conn: &Connection, tx: &mut SendStream, rx: &mut RecvStream) -> Result<()> {
    ensure!(
        conn.alpn() == ALPN && tx.id() == rx.id() && u64::from(rx.id()) == 0,
        "Invalid helper stream"
    );
    timeout(SETUP, async {
        let mut token = [0; 32];
        rx.read_exact(&mut token).await?;
        let index = usize::from(rx.read_u8().await?);
        {
            let mut pending = PENDING.lock().unwrap();
            let session = pending.get_mut(&token).context("Unknown helper session")?;
            ensure!(
                session.peer == conn.remote_id() && direct(conn, session.remote),
                "Unexpected helper peer or route"
            );
            let slot = session
                .slots
                .get_mut(index)
                .context("Invalid helper slot")?;
            ensure!(slot.is_none(), "Duplicate helper");
            *slot = Some(helper(conn.clone(), session.remote));
        }
        tx.write_u8(1).await?;
        tx.finish()?;
        anyhow::Ok(())
    })
    .await
    .context("Helper registration timed out")?
}

async fn dial(
    endpoint: &Endpoint,
    peer: EndpointId,
    remote: SocketAddr,
    options: ConnectOptions,
    token: Ticket,
    index: usize,
) -> Option<Helper> {
    let target = EndpointAddr::new(peer).with_ip_addr(remote);
    let conn = endpoint
        .connect_with_opts(target, ALPN, options)
        .await
        .ok()?
        .await
        .ok()?;
    if conn.remote_id() != peer || conn.alpn() != ALPN {
        return None;
    }
    conn.paths_stream()
        .wait_any(|path| path.is_selected() && path.remote_addr() == &TransportAddr::Ip(remote))
        .await?;
    let (mut tx, mut rx) = conn.open_bi().await.ok()?;
    let mut hello = [0; 35];
    hello[..2].copy_from_slice(&MARKER.to_be_bytes());
    hello[2..34].copy_from_slice(&token);
    hello[34] = index as u8;
    tx.write_all(&hello).await.ok()?;
    tx.finish().ok()?;
    if rx.read_u8().await.ok()? != 1 || !direct(&conn, remote) {
        return None;
    }
    Some(helper(conn, remote))
}

fn mask(count: usize) -> u32 {
    ((1u64 << count) - 1) as u32
}

async fn receive(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    count: usize,
) -> Result<Vec<Helper>> {
    let Some((_, remote)) = route(conn).filter(|_| count > 0) else {
        tx.write_u8(0).await?;
        return Ok(Vec::new());
    };
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let token = ticket(conn, tx.id().into(), sequence)?;
    let Some(_registration) = Registration::reserve(token, conn.remote_id(), remote, count) else {
        tx.write_u8(0).await?;
        return Ok(Vec::new());
    };
    let mut offer = [0; 9];
    offer[0] = count as u8;
    offer[1..].copy_from_slice(&sequence.to_be_bytes());
    tx.write_all(&offer).await?;
    let requested = rx.read_u32().await?;
    ensure!(requested & !mask(count) == 0, "Invalid helper mask");
    let pending = PENDING
        .lock()
        .unwrap()
        .remove(&token)
        .context("Lost helper session")?;
    let mut accepted = 0;
    let mut helpers = Vec::new();
    for (i, slot) in pending.slots.into_iter().enumerate() {
        if let Some(h) = slot
            && requested & (1 << i) != 0
            && direct(&h.conn, remote)
        {
            accepted |= 1 << i;
            helpers.push(h);
        }
    }
    tx.write_u32(accepted).await?;
    Ok(helpers)
}

async fn send(
    endpoint: &Endpoint,
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    count: usize,
) -> Result<Vec<Helper>> {
    let offered = usize::from(rx.read_u8().await?);
    ensure!(offered <= MAX_HELPERS, "Invalid helper offer");
    if offered == 0 {
        return Ok(Vec::new());
    }
    let count = count.min(offered);
    let token = ticket(conn, tx.id().into(), rx.read_u64().await?)?;
    let mut slots = Vec::new();
    if count > 0
        && let Some((_, remote)) = route(conn)
    {
        let options = ConnectOptions::new().with_transport_config(quic(count));
        slots = join_all((0..count).map(|i| {
            let dial = dial(
                endpoint,
                conn.remote_id(),
                remote,
                options.clone(),
                token,
                i,
            );
            async move { timeout(SETUP, dial).await.ok().flatten() }
        }))
        .await;
    }
    let requested = slots
        .iter()
        .enumerate()
        .fold(0u32, |m, (i, slot)| m | (u32::from(slot.is_some()) << i));
    tx.write_u32(requested).await?;
    let accepted = rx.read_u32().await?;
    ensure!(accepted & !requested == 0, "Invalid helper acceptance");
    Ok(slots
        .into_iter()
        .enumerate()
        .filter_map(|(i, h)| h.filter(|_| accepted & (1 << i) != 0))
        .collect())
}

pub async fn negotiate(
    endpoint: &Endpoint,
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    requested: usize,
) -> Result<Vec<Helper>> {
    ensure!(
        tx.id() == rx.id() && conn.alpn() == ALPN,
        "Invalid helper control stream"
    );
    let count = requested.min(MAX_HELPERS);
    timeout(NEGOTIATION_TIMEOUT, async {
        if incoming {
            receive(conn, tx, rx, count).await
        } else {
            send(endpoint, conn, tx, rx, count).await
        }
    })
    .await
    .context("Shared helper negotiation timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use tokio::task::JoinSet;

    async fn listen(endpoint: &Endpoint, count: usize, refuse: usize) -> Result<()> {
        let mut tasks = JoinSet::new();
        for i in 0..count {
            let attempt = endpoint.accept().await.context("closed")?;
            if i < refuse {
                attempt.refuse();
                continue;
            }
            tasks.spawn(async move {
                let conn = attempt.await?;
                let (mut ack, mut hello) = conn.accept_bi().await?;
                ensure!(hello.read_u16().await? == MARKER);
                accept(&conn, &mut ack, &mut hello).await
            });
        }
        while let Some(task) = tasks.join_next().await {
            task??;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_transfers_exclude_failed_slots_and_stay_separate() -> Result<()> {
        let (a, b, client, server) = super::super::tests::control().await?;
        let control = async || {
            let (mut tx, rx) = client.open_bi().await?;
            tx.write_u8(1).await?;
            let (out, mut input) = server.accept_bi().await?;
            assert_eq!(input.read_u8().await?, 1);
            ensure!(tx.id() == out.id());
            anyhow::Ok((tx, rx, out, input))
        };
        let first = control().await?;
        let second = control().await?;
        let transfer = async |(mut tx, mut rx, mut out, mut input)| {
            let (left, right) = tokio::try_join!(
                negotiate(&a, &client, &mut tx, &mut rx, false, 3),
                negotiate(&b, &server, &mut out, &mut input, true, 5)
            )?;
            ensure!(left.len() == right.len());
            let mut tags = HashSet::new();
            for (l, r) in left.iter().zip(&right) {
                let tag = ticket(&l.conn, 0, 0)?;
                ensure!(tag == ticket(&r.conn, 0, 0)?);
                ensure!(tags.insert(tag));
            }
            anyhow::Ok(tags)
        };
        let (left, right, ()) = timeout(NEGOTIATION_TIMEOUT, async {
            tokio::try_join!(transfer(first), transfer(second), listen(&b, 6, 1))
        })
        .await??;
        assert!(left.is_disjoint(&right));
        assert_eq!(left.len() + right.len(), 5);
        tokio::join!(a.close(), b.close());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn independent_connections_share_one_udp_pair() -> Result<()> {
        let (a, b, client, server) = super::super::tests::control().await?;
        let (mut tx, mut rx) = client.open_bi().await?;
        tx.write_u8(1).await?;
        let (mut out, mut input) = server.accept_bi().await?;
        assert_eq!(input.read_u8().await?, 1);
        let start = std::time::Instant::now();
        let (left, right, ()) = timeout(NEGOTIATION_TIMEOUT, async {
            tokio::try_join!(
                negotiate(&a, &client, &mut tx, &mut rx, false, 7),
                negotiate(&b, &server, &mut out, &mut input, true, 7),
                listen(&b, 7, 0)
            )
        })
        .await??;
        eprintln!(
            "Shared endpoint negotiated {} extra connections in {:?}",
            left.len(),
            start.elapsed()
        );
        assert_eq!((left.len(), right.len()), (7, 7));
        for (primary, lanes, ep) in [(&client, &left, &a), (&server, &right, &b)] {
            assert_eq!(ep.bound_sockets().len(), 1);
            let mut ids = HashSet::from([primary.stable_id()]);
            for h in lanes {
                assert!(ids.insert(h.conn.stable_id()));
                assert_eq!(route(&h.conn), route(primary));
                assert_eq!(h.conn.remote_id(), primary.remote_id());
                assert_eq!(h.conn.alpn(), ALPN);
            }
        }
        for (i, (l, r)) in left.iter().zip(&right).enumerate() {
            let (mut req, mut reply) = r.conn.open_bi().await?;
            req.write_u8(i as u8).await?;
            let (mut data, mut input) = l.conn.accept_bi().await?;
            assert_eq!(input.read_u8().await?, i as u8);
            data.write_all(b"verified").await?;
            data.finish()?;
            assert_eq!(reply.read_to_end(8).await?, b"verified");
        }
        for (sender, receiver) in [(0, 7), (7, 0)] {
            let (l, r) = tokio::try_join!(
                negotiate(&a, &client, &mut tx, &mut rx, false, sender),
                negotiate(&b, &server, &mut out, &mut input, true, receiver)
            )?;
            assert!(l.is_empty() && r.is_empty());
        }
        drop((left, right));
        tokio::join!(a.close(), b.close());
        Ok(())
    }
}
