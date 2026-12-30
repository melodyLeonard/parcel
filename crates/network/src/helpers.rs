use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::future::join_all;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, TransportAddr,
    endpoint::{
        Connection, IncomingAddr, LocalTransportAddr, NetReportConfig, PortmapperConfig,
        QuicTransportConfig, RecvStream, SendStream, presets,
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};

pub mod shared;

pub const MAX_HELPERS: usize = 32;
const ALPN: &[u8] = b"parcel/helper/1";
const SETUP: Duration = Duration::from_millis(1500);
static SOCKETS: Semaphore = Semaphore::const_new(2 * MAX_HELPERS);

pub struct Helper {
    pub conn: Connection,
    _socket: Option<Socket>,
    _guard: Option<shared::PathGuard>,
}

struct Socket {
    endpoint: Endpoint,
    permit: Option<SemaphorePermit<'static>>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let endpoint = self.endpoint.clone();
            let permit = self.permit.take();
            runtime.spawn(async move {
                let _ = timeout(Duration::from_secs(3), endpoint.close()).await;
                drop(permit);
            });
        }
    }
}

struct Ready {
    index: usize,
    socket: Socket,
    remote: SocketAddr,
}

fn route(conn: &Connection) -> Option<(IpAddr, SocketAddr)> {
    let paths = conn.paths();
    let path = paths.iter().find(|path| path.is_selected())?;
    let TransportAddr::Ip(remote) = *path.remote_addr() else {
        return None;
    };
    let local = match path.local_addr() {
        LocalTransportAddr::Ip(Some(ip)) => ip.to_canonical(),
        LocalTransportAddr::Ip(None) => {
            let addr = if remote.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let sock = std::net::UdpSocket::bind(addr).ok()?;
            sock.connect(remote).ok()?;
            sock.local_addr().ok()?.ip()
        }
        _ => return None,
    };
    (local.is_ipv4() == remote.is_ipv4() && !local.is_unspecified()).then_some((local, remote))
}

fn ports(conn: &Connection, stream: u64) -> Result<[u16; MAX_HELPERS * 2]> {
    // The control stream authenticates public keys. Neither peer supplies a dial target.
    let mut bytes = [0u8; MAX_HELPERS * 4];
    conn.export_keying_material(
        &mut bytes,
        b"EXPORTER-parcel-helper-ports-v1",
        &stream.to_be_bytes(),
    )
    .ok()
    .context("Cannot derive helper ports")?;
    let mut ports = [0; MAX_HELPERS * 2];
    for (i, &pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let mut port = 49152 | u16::from_be_bytes(pair);
        while ports[..i].contains(&port) {
            port = 49152 | port.wrapping_add(1);
        }
        ports[i] = port;
    }
    Ok(ports)
}

fn quic(count: usize) -> QuicTransportConfig {
    let mib = if cfg!(any(target_os = "ios", target_os = "android")) {
        24
    } else {
        64
    };
    let budget = ((mib << 20) / count as u32).min(16 << 20);
    QuicTransportConfig::builder()
        .congestion_controller_factory(Arc::new(noq_proto::congestion::Bbr3Config::default()))
        .stream_receive_window(budget.into())
        .receive_window(budget.into())
        .send_window(budget.into())
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams(0u32.into())
        .datagram_receive_buffer_size(None)
        .build()
}

impl Ready {
    async fn prepare(
        index: usize,
        local: SocketAddr,
        remote: SocketAddr,
        incoming: bool,
        quic: QuicTransportConfig,
    ) -> Option<Self> {
        let permit = SOCKETS.try_acquire().ok()?;
        let mut builder = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr(local)
            .ok()?
            .portmapper_config(PortmapperConfig::Disabled)
            .net_report_config(NetReportConfig::minimal())
            .transport_config(quic);
        if incoming {
            builder = builder.alpns(vec![ALPN.to_vec()]);
        }
        let endpoint = builder.bind().await.ok()?;
        Some(Self {
            index,
            socket: Socket {
                endpoint,
                permit: Some(permit),
            },
            remote,
        })
    }

    async fn establish(
        self,
        incoming: bool,
        id: EndpointId,
        punch: bool,
    ) -> Option<(usize, Helper)> {
        let endpoint = &self.socket.endpoint;
        let target = EndpointAddr::new(id).with_ip_addr(self.remote);
        let conn = if incoming {
            let accept = async {
                let attempt = endpoint.accept().await?;
                if !matches!(attempt.remote_addr(), IncomingAddr::Ip(addr) if addr.ip().to_canonical() == self.remote.ip())
                {
                    attempt.refuse();
                    return None;
                }
                attempt.await.ok()
            };
            tokio::pin!(accept);
            // An outbound Initial lets a port-preserving NAT admit the other peer's Initial.
            tokio::select! {
                result = &mut accept => result?,
                _ = endpoint.connect(target, ALPN), if punch => accept.await?,
            }
        } else {
            endpoint.connect(target, ALPN).await.ok()?
        };
        if conn.remote_id() != id || conn.alpn() != ALPN {
            return None;
        }
        conn.paths_stream().wait_any(|path| {
            path.is_selected() && matches!(path.remote_addr(), TransportAddr::Ip(a) if a.ip() == self.remote.ip())
        }).await?;
        Some((
            self.index,
            Helper {
                conn,
                _socket: Some(self.socket),
                _guard: None,
            },
        ))
    }
}

pub async fn negotiate(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    requested: usize,
) -> Result<Vec<Helper>> {
    ensure!(tx.id() == rx.id(), "Mismatched helper control stream");
    timeout(
        Duration::from_secs(7),
        exchange(conn, tx, rx, incoming, requested.min(MAX_HELPERS)),
    )
    .await
    .context("Helper negotiation timed out")?
}

async fn exchange(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    count: usize,
) -> Result<Vec<Helper>> {
    let mut ready = Vec::new();
    if count > 0
        && let Some((local, remote)) = route(conn)
    {
        let ports = ports(conn, tx.id().into())?;
        let config = quic(count);
        let binds = (0..count).map(|i| {
            let j = 2 * i + usize::from(incoming);
            let local = SocketAddr::new(local, ports[j]);
            let peer = SocketAddr::new(remote.ip(), ports[j ^ 1]);
            Ready::prepare(i, local, peer, incoming, config.clone())
        });
        if let Ok(sockets) = timeout(SETUP, join_all(binds)).await {
            ready.extend(sockets.into_iter().flatten());
        }
    }
    let local_mask = ready.iter().fold(0u32, |mask, r| mask | (1 << r.index));
    let mut offer = local_mask.to_be_bytes().to_vec();
    for r in &ready {
        offer.extend_from_slice(r.socket.endpoint.id().as_bytes());
    }
    tx.write_all(&offer).await?;
    let peer_mask = rx.read_u32().await?;
    let mut ids = [None; MAX_HELPERS];
    for i in 0..MAX_HELPERS {
        if peer_mask & (1 << i) != 0 {
            let mut bytes = [0; 32];
            rx.read_exact(&mut bytes).await?;
            let id = EndpointId::from_bytes(&bytes)?;
            ensure!(
                id != conn.remote_id() && !ids.contains(&Some(id)),
                "Invalid helper identity"
            );
            ids[i] = Some(id);
        }
    }
    let common = local_mask & peer_mask;
    if common == 0 {
        return Ok(Vec::new());
    }
    let connects = ready.into_iter().filter_map(|r| {
        let id = ids[r.index]?;
        let punch = !crate::discovery::local(&r.remote);
        Some(async move {
            timeout(SETUP, r.establish(incoming, id, punch))
                .await
                .ok()
                .flatten()
        })
    });
    let connected = join_all(connects)
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let local = connected.iter().fold(0u32, |mask, (i, _)| mask | (1 << i));
    tx.write_u32(local).await?;
    let peer = rx.read_u32().await?;
    ensure!(peer & !common == 0, "Invalid helper confirmation");
    Ok(connected
        .into_iter()
        .filter_map(|(i, helper)| (peer & (1 << i) != 0).then_some(helper))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    async fn endpoint() -> Result<Endpoint> {
        Ok(Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")?
            .alpns(vec![crate::ALPN.to_vec()])
            .net_report_config(NetReportConfig::minimal())
            .portmapper_config(PortmapperConfig::Disabled)
            .bind()
            .await?)
    }

    pub(super) async fn control() -> Result<(Endpoint, Endpoint, Connection, Connection)> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let addr = EndpointAddr::new(b.id()).with_ip_addr(b.bound_sockets()[0]);
        let (client, server) = timeout(Duration::from_secs(4), async {
            tokio::try_join!(
                async { anyhow::Ok(a.connect(addr, crate::ALPN).await?) },
                async { anyhow::Ok(b.accept().await.context("closed")?.await?) }
            )
        })
        .await??;
        Ok((a, b, client, server))
    }

    #[tokio::test]
    async fn independently_authenticated_sockets_are_paired_in_order() -> Result<()> {
        check_sockets(4).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "opens 64 temporary loopback sockets"]
    async fn maximum_helper_count() -> Result<()> {
        check_sockets(MAX_HELPERS).await
    }

    async fn check_sockets(count: usize) -> Result<()> {
        let (a, b, client, server) = control().await?;
        let (mut tx, mut rx) = client.open_bi().await?;
        tx.write_u8(1).await?;
        let (mut out, mut input) = server.accept_bi().await?;
        assert_eq!(input.read_u8().await?, 1);
        let start = std::time::Instant::now();
        let (left, right) = tokio::try_join!(
            negotiate(&client, &mut tx, &mut rx, false, count + 1),
            negotiate(&server, &mut out, &mut input, true, count),
        )?;
        eprintln!(
            "{} independent QUIC helpers in {:?}",
            left.len(),
            start.elapsed()
        );
        assert_eq!(left.len(), right.len());
        assert!((count.saturating_sub(2)..=count).contains(&left.len()));
        let mut addresses = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for (i, (l, r)) in left.iter().zip(&right).enumerate() {
            for (local, peer) in [(l, r), (r, l)] {
                let ep = &local._socket.as_ref().unwrap().endpoint;
                assert!(ep.address_lookup()?.is_empty());
                assert!(ep.addr().relay_urls().next().is_none());
                assert_eq!(ep.bound_sockets().len(), 1);
                assert!(addresses.insert(ep.bound_sockets()[0]));
                assert!(keys.insert(ep.id()));
                assert_eq!(
                    local.conn.remote_id(),
                    peer._socket.as_ref().unwrap().endpoint.id()
                );
                assert!(local.conn.paths().iter().all(|p| p.is_ip()));
            }
            timeout(Duration::from_secs(2), async {
                let (mut req, mut reply) = r.conn.open_bi().await?;
                req.write_u8(i as u8).await?;
                let (mut data, mut input) = l.conn.accept_bi().await?;
                assert_eq!(input.read_u8().await?, i as u8);
                data.write_all(b"verified").await?;
                data.finish()?;
                assert_eq!(reply.read_to_end(8).await?, b"verified");
                anyhow::Ok(())
            })
            .await??;
        }
        let (empty_a, empty_b) = tokio::try_join!(
            negotiate(&client, &mut tx, &mut rx, false, 0),
            negotiate(&server, &mut out, &mut input, true, 2),
        )?;
        assert!(empty_a.is_empty() && empty_b.is_empty());
        out.write_u8(9).await?;
        assert_eq!(rx.read_u8().await?, 9);
        drop((left, right));
        tokio::join!(a.close(), b.close());
        Ok(())
    }

    #[tokio::test]
    async fn mismatched_session_identity_rejected() -> Result<()> {
        check_simultaneous(false).await
    }

    #[tokio::test]
    async fn simultaneous_initials_establish_one_session() -> Result<()> {
        check_simultaneous(true).await
    }

    async fn check_simultaneous(correct_key: bool) -> Result<()> {
        let local = "127.0.0.1:0".parse::<SocketAddr>()?;
        let mut a = Ready::prepare(0, local, local, false, quic(1))
            .await
            .context("sender bind")?;
        let mut b = Ready::prepare(0, local, local, true, quic(1))
            .await
            .context("receiver bind")?;
        a.remote = b.socket.endpoint.bound_sockets()[0];
        b.remote = a.socket.endpoint.bound_sockets()[0];
        let receiver = b.socket.endpoint.id();
        let sender = if correct_key {
            a.socket.endpoint.id()
        } else {
            iroh::SecretKey::generate().public()
        };
        let (outgoing, incoming) = timeout(SETUP, async {
            tokio::join!(
                a.establish(false, receiver, true),
                b.establish(true, sender, true)
            )
        })
        .await?;
        assert_eq!(incoming.is_some(), correct_key);
        if correct_key {
            assert!(outgoing.is_some());
        }
        Ok(())
    }
}
