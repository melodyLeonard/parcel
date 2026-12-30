use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::future::{BoxFuture, try_join_all};
use iroh::{
    TransportAddr,
    endpoint::{Connection, LocalTransportAddr, RecvStream, SendStream},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        ClientConfig, RootCertStore, ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName},
        server::WebPkiClientVerifier,
        version::TLS13,
    },
};

use crate::discovery::local;

#[cfg(target_vendor = "apple")]
mod direct;

pub trait Channel: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Channel for T {}
type Socket = Box<dyn Channel>;
pub type Lane = tokio_rustls::TlsStream<Socket>;

pub struct Candidate {
    task: tokio::task::JoinHandle<Option<Vec<Socket>>>,
    cancelled: Arc<AtomicBool>,
    standby: Option<BoxFuture<'static, Option<Lane>>>,
    calibrated: Option<usize>,
}

impl Candidate {
    fn new(task: tokio::task::JoinHandle<Option<Vec<Socket>>>) -> Self {
        Self {
            task,
            cancelled: Arc::default(),
            standby: None,
            calibrated: None,
        }
    }

    pub fn with_standby(
        mut self,
        standby: impl Future<Output = Option<Lane>> + Send + 'static,
    ) -> Self {
        self.standby = Some(Box::pin(standby));
        self
    }

    pub fn calibrated_count(&self) -> Option<usize> {
        self.calibrated
    }

    async fn sockets(mut self) -> Option<Vec<Socket>> {
        (&mut self.task).await.ok().flatten()
    }
}

impl Drop for Candidate {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.task.abort();
    }
}

#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
#[derive(Clone, Copy)]
enum Attempt {
    Regular,
    Trial(u32),
    Warm(u64),
}

pub fn on_lan(conn: &Connection) -> bool {
    route(conn).is_some()
}

pub fn can_compare(conn: &Connection, size: u64) -> bool {
    cfg!(target_vendor = "apple")
        && size >= 128 << 20
        && route(conn)
            .is_some_and(|(addr, peer)| !addr.ip().is_loopback() && addr.ip() != peer.ip())
}

pub fn start_direct(conn: &Connection, incoming: bool, limit: usize) -> Candidate {
    start_candidate(conn, incoming, limit.min(MAX_LANES), Attempt::Regular)
}

pub fn start_apple_trial(
    conn: &Connection,
    incoming: bool,
    count: usize,
    attempt: u32,
) -> Candidate {
    if !count.is_power_of_two() || count > MAX_LANES {
        return Candidate::new(tokio::spawn(async { None }));
    }
    start_candidate(conn, incoming, count, Attempt::Trial(attempt))
}

fn start_candidate(conn: &Connection, incoming: bool, limit: usize, attempt: Attempt) -> Candidate {
    #[cfg(target_vendor = "apple")]
    {
        let conn = conn.clone();
        let cancelled = Arc::<AtomicBool>::default();
        let flag = cancelled.clone();
        let task = tokio::task::spawn_blocking(move || {
            direct::connect(conn, incoming, limit, attempt, &flag)
        });
        Candidate {
            task,
            cancelled,
            standby: None,
            calibrated: matches!(attempt, Attempt::Trial(_)).then_some(limit),
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let _ = (conn, incoming, limit, attempt);
        Candidate::new(tokio::spawn(async { None }))
    }
}

const NAME: &str = "transfer.parcel.invalid";
const MAX_LANES: usize = 32;
const SETUP: Duration = Duration::from_secs(2);

struct Ready {
    incoming: bool,
    lan: Option<(SocketAddr, SocketAddr)>,
    listener: Option<TcpListener>,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

// The selected QUIC path fixes both IP addresses. Neither side accepts a dial target on the wire.
fn route(conn: &Connection) -> Option<(SocketAddr, SocketAddr)> {
    let paths = conn.paths();
    let path = paths.iter().find(|p| p.is_selected())?;
    let TransportAddr::Ip(mut remote) = *path.remote_addr() else {
        return None;
    };
    let local_ip = match path.local_addr() {
        LocalTransportAddr::Ip(Some(ip)) => *ip,
        _ => {
            let sock = std::net::UdpSocket::bind(if remote.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            })
            .ok()?;
            sock.connect(remote).ok()?;
            sock.local_addr().ok()?.ip()
        }
    };
    let mut bytes = [0; 2];
    conn.export_keying_material(&mut bytes, b"EXPORTER-parcel-lan-port-v1", &[])
        .ok()?;
    let port = 49152 | u16::from_be_bytes(bytes);
    remote.set_port(port);
    let mut bind = SocketAddr::new(local_ip, port);
    if let (SocketAddr::V6(local), SocketAddr::V6(peer)) = (&mut bind, remote) {
        if local.ip().is_unicast_link_local() {
            local.set_scope_id(peer.scope_id());
        }
        // A Wi-Fi network can assign globally routable addresses on its own IPv6 /64.
        if local.ip().octets()[..8] == peer.ip().octets()[..8] {
            return Some((bind, remote));
        }
    }
    (local(&bind) && local(&remote)).then_some((bind, remote))
}

impl Ready {
    async fn new(conn: &Connection, incoming: bool) -> Option<Self> {
        let mut ready = Self::identity(conn, incoming)?;
        let (bind, _) = ready.lan?;
        if incoming {
            ready.listener = TcpListener::bind(bind).await.ok();
        }
        Some(ready)
    }

    fn identity(conn: &Connection, incoming: bool) -> Option<Self> {
        let identity = rcgen::generate_simple_self_signed(vec![NAME.into()]).ok()?;
        Some(Self {
            incoming,
            lan: route(conn),
            listener: None,
            cert: identity.cert.into(),
            key: PrivateKeyDer::Pkcs8(identity.signing_key.serialize_der().into()),
        })
    }

    async fn connect(&self, peer: &CertificateDer<'static>, count: usize) -> Result<Vec<Lane>> {
        ensure!(
            !self.incoming || self.listener.is_some(),
            "LAN socket is busy"
        );
        let (local, remote) = self.lan.context("No local address")?;
        let streams = try_join_all((0..count).map(|_| async {
            let socket = if let Some(listener) = &self.listener {
                let (socket, source) = listener.accept().await?;
                ensure!(source.ip() == remote.ip(), "Unexpected LAN peer");
                socket
            } else {
                let socket = if local.is_ipv4() {
                    TcpSocket::new_v4()?
                } else {
                    TcpSocket::new_v6()?
                };
                let mut bind = local;
                bind.set_port(0);
                #[cfg(target_os = "macos")]
                crate::usb::pin_link_local(&socket, bind.ip())?;
                socket.bind(bind)?;
                socket.connect(remote).await?
            };
            socket.set_nodelay(true)?;
            Ok::<Socket, anyhow::Error>(Box::new(socket))
        }))
        .await?;
        self.secure(peer, streams).await
    }

    async fn secure(
        &self,
        peer: &CertificateDer<'static>,
        streams: Vec<Socket>,
    ) -> Result<Vec<Lane>> {
        let provider = iroh::tls::default_provider();
        let mut roots = RootCertStore::empty();
        roots.add(peer.clone())?;
        let lanes = if self.incoming {
            let verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                    .build()?;
            let server = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&TLS13])?
                .with_client_cert_verifier(verifier)
                .with_single_cert(vec![self.cert.clone()], self.key.clone_key())?;
            let acceptor = TlsAcceptor::from(Arc::new(server));
            let accept =
                |socket| async { anyhow::Ok(Lane::Server(acceptor.accept(socket).await?)) };
            try_join_all(streams.into_iter().map(accept)).await?
        } else {
            let client = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&TLS13])?
                .with_root_certificates(roots)
                .with_client_auth_cert(vec![self.cert.clone()], self.key.clone_key())?;
            let connector = TlsConnector::from(Arc::new(client));
            let dial = |socket| async {
                anyhow::Ok(Lane::Client(
                    connector
                        .connect(ServerName::try_from(NAME)?, socket)
                        .await?,
                ))
            };
            try_join_all(streams.into_iter().map(dial)).await?
        };
        for lane in &lanes {
            let chain = lane
                .get_ref()
                .1
                .peer_certificates()
                .context("Missing peer certificate")?;
            ensure!(chain.first() == Some(peer), "LAN peer certificate changed");
        }
        Ok(lanes)
    }
}

const LAN: u8 = 1;
const ALTERNATE: u8 = 2;

async fn probe(lanes: &mut [Lane], incoming: bool) -> Result<Duration> {
    let rounds = 32 / lanes.len();
    let start = Instant::now();
    try_join_all(lanes.iter_mut().map(|lane| async move {
        let mut block = vec![0; 64 << 10];
        if incoming {
            for _ in 0..rounds {
                lane.read_exact(&mut block).await?;
            }
            lane.write_u8(1).await?;
            lane.flush().await?;
        } else {
            for _ in 0..rounds {
                lane.write_all(&block).await?;
            }
            lane.flush().await?;
            ensure!(lane.read_u8().await? == 1, "Invalid probe reply");
        }
        anyhow::Ok(())
    }))
    .await?;
    Ok(start.elapsed())
}

async fn common(tx: &mut SendStream, rx: &mut RecvStream, local: u8, allowed: u8) -> Result<u8> {
    tx.write_u8(local).await?;
    let remote = rx.read_u8().await?;
    ensure!(remote & !allowed == 0, "Invalid transport flags");
    Ok(local & remote)
}

async fn exchange_certificate(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    ready: Option<&Ready>,
) -> Result<Option<CertificateDer<'static>>> {
    let cert: &[u8] = ready.map_or(&[], |r| r.cert.as_ref());
    tx.write_u16(cert.len() as u16).await?;
    tx.write_all(cert).await?;
    let len = rx.read_u16().await? as usize;
    ensure!(len <= 2048, "Oversized peer certificate");
    let mut der = vec![0; len];
    rx.read_exact(&mut der).await?;
    Ok((len != 0).then(|| der.into()))
}

pub async fn apple_trial(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    count: usize,
    candidate: Candidate,
) -> Result<Vec<Lane>> {
    ensure!(
        count.is_power_of_two() && count <= MAX_LANES,
        "Invalid Apple lane count"
    );
    tx.write_u8(count as u8).await?;
    if usize::from(rx.read_u8().await?) != count {
        return Ok(Vec::new());
    }
    secure_candidate(
        conn,
        tx,
        rx,
        incoming,
        count,
        candidate,
        Duration::from_secs(13),
    )
    .await
}

pub async fn warm_apple(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
) -> Result<Option<Lane>> {
    ensure!(tx.id() == rx.id(), "Mismatched Apple discovery stream");
    let candidate = start_candidate(conn, incoming, 1, Attempt::Warm(tx.id().into()));
    let mut lanes = secure_candidate(
        conn,
        tx,
        rx,
        incoming,
        1,
        candidate,
        Duration::from_secs(11),
    )
    .await?;
    Ok(lanes.pop())
}

// A public control path can still negotiate a nearby Apple data path.
pub async fn nearby(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    count: usize,
) -> Result<Vec<Lane>> {
    let count = count.clamp(1, 4);
    let candidate = start_direct(conn, incoming, count);
    secure_candidate(
        conn,
        tx,
        rx,
        incoming,
        count,
        candidate,
        Duration::from_millis(1600),
    )
    .await
}

async fn secure_candidate(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    count: usize,
    candidate: Candidate,
    wait: Duration,
) -> Result<Vec<Lane>> {
    let ready = Ready::identity(conn, incoming);
    let peer = exchange_certificate(tx, rx, ready.as_ref()).await?;
    let (Some(ready), Some(peer)) = (ready, peer) else {
        return Ok(Vec::new());
    };
    let setup = async {
        let sockets = candidate.sockets().await?;
        if sockets.len() != count {
            return None;
        }
        ready.secure(&peer, sockets).await.ok()
    };
    let lanes = timeout(wait, setup)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if common(tx, rx, u8::from(lanes.len() == count), 1).await? == 1 {
        Ok(lanes)
    } else {
        Ok(Vec::new())
    }
}

fn preferred_path(router: Duration, direct: Duration) -> u8 {
    if direct <= router + router / 4 {
        ALTERNATE
    } else {
        LAN
    }
}

async fn compare(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    lan: &mut [Lane],
    alt: &mut [Lane],
    confirm_lan: bool,
) -> Result<u8> {
    // A cold peer-to-peer radio can lose a single short probe.
    for pass in 0..=u8::from(confirm_lan) {
        let mut times = [Duration::MAX; 2];
        let mut available = 0;
        for (index, lanes) in [&mut *lan, &mut *alt].into_iter().enumerate() {
            if let Ok(Ok(elapsed)) = timeout(SETUP, probe(lanes, incoming)).await {
                times[index] = elapsed;
                available |= 1 << index;
            }
            // Keep the probes separate even if one end times out.
            available = common(tx, rx, available, LAN | ALTERNATE).await?;
        }
        if available != LAN | ALTERNATE {
            return Ok(available);
        }
        let choice = if incoming {
            let choice = rx.read_u8().await?;
            ensure!(matches!(choice, LAN | ALTERNATE), "Invalid path choice");
            choice
        } else {
            let [router, other] = times;
            if std::env::var_os("PARCEL_TIMINGS").is_some() {
                eprintln!("Encrypted probes · LAN {router:?} · alternate {other:?}");
            }
            let choice = preferred_path(router, other);
            tx.write_u8(choice).await?;
            choice
        };
        if choice == ALTERNATE || pass != 0 {
            return Ok(choice);
        }
    }
    Ok(LAN)
}

// Both sides must confirm the entire set before any piece leaves the QUIC transport.
pub async fn negotiate(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    workers: usize,
    alternate: Option<Candidate>,
) -> Result<(Vec<Lane>, &'static str)> {
    negotiate_many(conn, tx, rx, incoming, workers.min(4), alternate).await
}

pub async fn negotiate_many(
    conn: &Connection,
    tx: &mut SendStream,
    rx: &mut RecvStream,
    incoming: bool,
    workers: usize,
    alternate: Option<Candidate>,
) -> Result<(Vec<Lane>, &'static str)> {
    ensure!((1..=MAX_LANES).contains(&workers), "Invalid TLS lane count");
    let ready = Ready::new(conn, incoming).await;
    let peer = exchange_certificate(tx, rx, ready.as_ref()).await?;
    let (Some(ready), Some(peer)) = (ready, peer) else {
        return Ok((vec![], "QUIC"));
    };
    let count = workers.min(MAX_LANES);
    let mut alternate = alternate;
    let standby = alternate
        .as_mut()
        .and_then(|candidate| candidate.standby.take());
    let upgraded = standby.is_some();
    let allowed = if alternate.is_some() {
        LAN | ALTERNATE
    } else {
        LAN
    };
    let setup = async {
        let sockets = alternate?.sockets().await?;
        if sockets.len() != count && (sockets.len() != 4 || count < 4) {
            return None;
        }
        ready.secure(&peer, sockets).await.ok()
    };
    let (lan, alt) = tokio::join!(
        timeout(SETUP, ready.connect(&peer, count)),
        timeout(Duration::from_secs(if upgraded { 10 } else { 5 }), setup)
    );
    let mut lan = lan.ok().and_then(Result::ok).unwrap_or_default();
    let mut alt = alt.ok().flatten().unwrap_or_default();
    let local = u8::from(!lan.is_empty()) | (u8::from(!alt.is_empty()) << 1);
    let mut choice = common(tx, rx, local, allowed).await?;
    if allowed != LAN && !incoming && std::env::var_os("PARCEL_TIMINGS").is_some() {
        eprintln!("Authenticated transports · local {local} · common {choice}");
    }
    if choice & ALTERNATE == 0
        && let Some(standby) = standby
    {
        let lane = timeout(Duration::from_millis(500), standby)
            .await
            .ok()
            .flatten();
        if common(tx, rx, u8::from(lane.is_some()), 1).await? == 1 {
            alt = lane.into_iter().collect();
            choice |= ALTERNATE;
        }
    }
    if choice == LAN | ALTERNATE {
        choice = compare(tx, rx, incoming, &mut lan, &mut alt, upgraded).await?;
    }
    Ok(match choice {
        LAN => (lan, "LAN TLS"),
        ALTERNATE => (alt, "Apple direct TLS"),
        _ => (vec![], "QUIC"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Network;

    #[test]
    fn prefer_direct_on_close_probes_but_keep_a_clear_lan_win() {
        let lan = Duration::from_millis(40);
        assert_eq!(preferred_path(lan, lan / 2), ALTERNATE);
        assert_eq!(preferred_path(lan, lan), ALTERNATE);
        assert_eq!(preferred_path(lan, Duration::from_millis(50)), ALTERNATE);
        assert_eq!(preferred_path(lan, lan * 2), LAN);
    }

    #[tokio::test]
    async fn both_roles_reject_a_different_certificate() -> Result<()> {
        for wrong_server in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let identity = |listener: Option<TcpListener>| -> Result<Ready> {
                let pair = rcgen::generate_simple_self_signed(vec![NAME.into()])?;
                Ok(Ready {
                    incoming: listener.is_some(),
                    lan: Some((addr, addr)),
                    listener,
                    cert: pair.cert.into(),
                    key: PrivateKeyDer::Pkcs8(pair.signing_key.serialize_der().into()),
                })
            };
            let client = identity(None)?;
            let server = identity(Some(listener))?;
            let mut client_pin = client.cert.clone();
            let mut server_pin = server.cert.clone();
            if wrong_server {
                server_pin = identity(None)?.cert;
            } else {
                client_pin = identity(None)?.cert;
            }
            let (dial, accept) = timeout(SETUP, async {
                tokio::join!(
                    client.connect(&server_pin, 1),
                    server.connect(&client_pin, 1)
                )
            })
            .await?;
            assert!(if wrong_server {
                dial.is_err()
            } else {
                accept.is_err()
            });
        }
        Ok(())
    }

    #[tokio::test]
    async fn authenticate_lanes_and_fall_back_when_port_busy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = Network::loopback(&dir.path().join("a"), "Sender").await?;
        let b = Network::loopback(&dir.path().join("b"), "Receiver").await?;
        let peer = a.add(&b.invite())?;
        let (client, server) = tokio::try_join!(a.dial(&peer.id), async {
            Ok(b.endpoint
                .accept()
                .await
                .context("Endpoint closed")?
                .await?)
        })?;
        let (mut atx, mut arx) = client.open_bi().await?;
        atx.write_u8(1).await?;
        let (mut btx, mut brx) = server.accept_bi().await?;
        assert_eq!(brx.read_u8().await?, 1);
        btx.write_u8(1).await?;
        assert_eq!(arx.read_u8().await?, 1);

        let (addr, _) = route(&server).context("No direct route")?;
        let occupied = TcpListener::bind(addr).await?;
        let ((left, _), (right, _)) = tokio::try_join!(
            negotiate(&client, &mut atx, &mut arx, false, 16, None),
            negotiate(&server, &mut btx, &mut brx, true, 16, None)
        )?;
        assert!(left.is_empty() && right.is_empty());
        let pair = |count| {
            let (x, y): (Vec<Socket>, Vec<Socket>) = (0..count)
                .map(|_| {
                    let (x, y) = tokio::io::duplex(65536);
                    (Box::new(x) as Socket, Box::new(y) as Socket)
                })
                .unzip();
            let direct = |sockets| Candidate::new(tokio::spawn(async move { Some(sockets) }));
            (direct(x), direct(y))
        };
        for count in [1, 2, 4, 8, 16, 32] {
            let (x, y) = pair(count);
            let (mut left, mut right) = tokio::try_join!(
                apple_trial(&client, &mut atx, &mut arx, false, count, x),
                apple_trial(&server, &mut btx, &mut brx, true, count, y)
            )?;
            assert_eq!((left.len(), right.len()), (count, count));
            for (i, (l, r)) in left.iter_mut().zip(&mut right).enumerate() {
                l.write_u8(i as u8).await?;
                l.flush().await?;
                assert_eq!(r.read_u8().await?, i as u8);
            }
        }
        let (x, y) = pair(4);
        let (left, right) = tokio::try_join!(
            apple_trial(&client, &mut atx, &mut arx, false, 32, x),
            apple_trial(&server, &mut btx, &mut brx, true, 32, y)
        )?;
        assert!(left.is_empty() && right.is_empty());
        let (x, y) = pair(4);
        let ((left, a_path), (right, b_path)) = tokio::try_join!(
            negotiate_many(&client, &mut atx, &mut arx, false, 32, Some(x)),
            negotiate_many(&server, &mut btx, &mut brx, true, 32, Some(y))
        )?;
        assert_eq!((a_path, b_path), ("Apple direct TLS", "Apple direct TLS"));
        assert_eq!((left.len(), right.len()), (4, 4));
        drop((left, right));
        let (x, y) = pair(1);
        let (s, r) = tokio::try_join!(
            apple_trial(&client, &mut atx, &mut arx, false, 1, x),
            apple_trial(&server, &mut btx, &mut brx, true, 1, y)
        )?;
        let failed = |mut lanes: Vec<Lane>| {
            Some(
                Candidate::new(tokio::spawn(async { None }))
                    .with_standby(async move { lanes.pop() }),
            )
        };
        let ((mut left, path_a), (mut right, path_b)) = tokio::try_join!(
            negotiate_many(&client, &mut atx, &mut arx, false, 8, failed(s)),
            negotiate_many(&server, &mut btx, &mut brx, true, 8, failed(r))
        )?;
        assert_eq!((path_a, path_b), ("Apple direct TLS", "Apple direct TLS"));
        assert_eq!((left.len(), right.len()), (1, 1));
        left[0].write_u8(47).await?;
        left[0].flush().await?;
        assert_eq!(right[0].read_u8().await?, 47);
        let ((left, path_a), (right, path_b)) = tokio::try_join!(
            negotiate_many(&client, &mut atx, &mut arx, false, 8, failed(left)),
            negotiate_many(&server, &mut btx, &mut brx, true, 8, failed(vec![]))
        )?;
        assert_eq!((path_a, path_b), ("QUIC", "QUIC"));
        assert!(left.is_empty() && right.is_empty());

        drop(occupied);
        let ((left, _), (right, _)) = tokio::try_join!(
            negotiate(&client, &mut atx, &mut arx, false, 16, None),
            negotiate(&server, &mut btx, &mut brx, true, 16, None)
        )?;
        assert_eq!(left.len(), 4);
        assert_eq!(right.len(), 4);
        for (_, conn) in left.iter().chain(&right).map(|lane| lane.get_ref()) {
            assert_eq!(
                conn.protocol_version(),
                Some(tokio_rustls::rustls::ProtocolVersion::TLSv1_3)
            );
            assert_eq!(conn.peer_certificates().unwrap().len(), 1);
        }
        drop((left, right));

        let candidate =
            |socket: Socket| Some(Candidate::new(tokio::spawn(async { Some(vec![socket]) })));
        let (a_alt, b_alt) = tokio::io::duplex(65536);
        let ((mut left, path_a), (mut right, path_b)) = tokio::try_join!(
            negotiate(
                &client,
                &mut atx,
                &mut arx,
                false,
                1,
                candidate(Box::new(a_alt))
            ),
            negotiate(
                &server,
                &mut btx,
                &mut brx,
                true,
                1,
                candidate(Box::new(b_alt))
            )
        )?;
        assert_eq!(path_a, path_b);
        assert_ne!(path_a, "QUIC");
        left[0].write_u8(42).await?;
        left[0].flush().await?;
        assert_eq!(right[0].read_u8().await?, 42);
        drop((left, right));

        let (socket, closed) = tokio::io::duplex(256);
        drop(closed);
        let failed = Some(Candidate::new(tokio::spawn(async { None })));
        let ((_, path_a), (_, path_b)) = tokio::try_join!(
            negotiate(
                &client,
                &mut atx,
                &mut arx,
                false,
                1,
                candidate(Box::new(socket))
            ),
            negotiate(&server, &mut btx, &mut brx, true, 1, failed)
        )?;
        assert_eq!(path_a, "LAN TLS");
        assert_eq!(path_b, path_a);
        a.close().await;
        b.close().await;
        Ok(())
    }
}
