mod common;

use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use parcel_core::{Network, Phase, Service, Transfer};
use parcel_torrent::PIECE_LEN;
use tempfile::{TempDir, tempdir};
use tokio::time::{sleep, timeout};

struct Pair {
    a: Service,
    b: Service,
    dir: TempDir,
}

#[tokio::test(flavor = "multi_thread")]
async fn outbound_service_reopens_contacts_without_an_inbox() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let state = root.join("sender");
    let b = common::local(&root.join("receiver"), &root.join("in"), "Receiver").await?;
    let open = || async {
        let net = Network::loopback_sender(&state, "Sender").await?;
        Service::from_network(&state, None, &[], net).await
    };
    let first = open().await?;
    first.network().add(&b.network().invite())?;
    let identity = first.network().id();
    first.close().await;
    drop(first);
    let a = open().await?;
    assert_eq!(a.network().id(), identity);
    assert!(!state.join("received").exists());
    assert!(
        a.network()
            .peers()
            .iter()
            .any(|p| p.saved && p.id == b.network().id())
    );
    fs::write(root.join("source"), b"share")?;
    let pair = Pair { a, b, dir };
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    wait_for(&pair.a, id, Phase::Complete).await?;
    let received = wait_for(&pair.b, id, Phase::Complete).await?;
    assert_eq!(fs::read(received.saved_as.unwrap())?, b"share");
    assert!(!pair.b.network().peers().iter().any(|p| p.id == identity));
    pair.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires public relay and address lookup"]
async fn internet_only_delivers_over_a_verified_relay() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let live = async |state: &Path, inbox: &Path, name: &str| {
        let net = Network::live_relay(state, name).await?;
        Service::from_network(state, Some(inbox), &[], net).await
    };
    let a = live(&root.join("sender"), &root.join("out"), "Sender").await?;
    let b = live(&root.join("receiver"), &root.join("in"), "Receiver").await?;
    assert!(a.network().endpoint.bound_sockets().is_empty());
    a.network().add(&b.network().invite())?;
    timeout(Duration::from_secs(25), b.network().endpoint.online()).await?;
    sleep(Duration::from_secs(3)).await;
    let data = vec![0x4b; 128 << 10];
    fs::write(root.join("source"), &data)?;
    let pair = Pair { a, b, dir };
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    let done = wait_for(&pair.a, id, Phase::Complete).await?;
    let received = wait_for(&pair.b, id, Phase::Complete).await?;
    assert_eq!(fs::read(received.saved_as.unwrap())?, data);
    assert_eq!(done.route, "Relay QUIC");
    assert_eq!(done.workers, 1);
    assert!(done.quic_path.as_ref().unwrap().sent > done.bytes);
    assert_eq!(received.route, "Relay QUIC");
    assert!(received.quic_path.as_ref().unwrap().received > done.bytes);
    let relay = done.relay.unwrap();
    assert!(relay.url.starts_with("https://"));
    assert!(relay.sent > done.bytes && relay.received > 0);
    let socket = &pair.a.network().endpoint.metrics().socket;
    assert_eq!(socket.send_ipv4.get() + socket.send_ipv6.get(), 0);
    assert!(socket.send_relay.get() >= done.bytes);
    assert!(
        pair.b
            .network()
            .endpoint
            .metrics()
            .socket
            .recv_data_relay
            .get()
            >= done.bytes
    );
    pair.stop().await;
    Ok(())
}

impl Pair {
    async fn start() -> Result<Self> {
        let dir = tempdir()?;
        let root = dir.path();
        let a = common::local(&root.join("sender"), &root.join("out"), "Sender").await?;
        let b = common::local(&root.join("receiver"), &root.join("in"), "Receiver").await?;
        a.network().add(&b.network().invite())?;
        Ok(Self { a, b, dir })
    }

    fn send(&self) -> Result<u64> {
        self.a.send(
            &self.b.network().id(),
            File::open(self.dir.path().join("source"))?,
            "movie.mov".into(),
        )
    }

    async fn stop(&self) {
        tokio::join!(self.a.close(), self.b.close());
    }
}

async fn wait_for(s: &Service, id: u64, phase: Phase) -> Result<Transfer> {
    let seconds = if phase == Phase::Complete {
        let bytes = s
            .transfers()
            .iter()
            .find(|t| t.id == id)
            .map_or(0, |t| t.size);
        120 + (bytes >> 22)
    } else {
        10
    };
    timeout(Duration::from_secs(seconds), async {
        loop {
            if let Some(t) = s.transfers().into_iter().find(|t| t.id == id) {
                if t.phase == phase {
                    return Ok(t);
                }
                ensure!(!t.phase.finished(), "Expected {phase:?}, got {t:?}");
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .with_context(|| {
        format!(
            "Waiting for {id} to reach {phase:?} on {}. Transfers {:?}",
            s.network().name(),
            s.transfers()
        )
    })?
}

#[tokio::test(flavor = "multi_thread")]
async fn rename_preserves_identity_and_active_transfer() -> Result<()> {
    let pair = Pair::start().await?;
    let network = pair.a.network().clone();
    let saved = pair.b.network().add(&network.invite())?;
    fs::write(pair.dir.path().join("source"), b"one")?;
    let first = pair.send()?;
    wait_for(&pair.b, first, Phase::Offered).await?;
    network.set_name("Desk")?;
    network.set_kind("laptop")?;
    assert!(network.set_name("bad\nname").is_err());
    assert!(network.set_kind("bad").is_err());
    assert_eq!(
        Network::inspect_invite(&pair.a.network().invite())?,
        (saved.id.clone(), "Desk".into())
    );
    pair.b.decide(first, true)?;
    wait_for(&pair.a, first, Phase::Complete).await?;
    let second = pair.send()?;
    let next = wait_for(&pair.b, second, Phase::Offered).await?;
    assert_eq!(next.peer, "Desk");
    let peer = pair
        .b
        .network()
        .peers()
        .into_iter()
        .find(|p| p.id == saved.id)
        .unwrap();
    assert!(peer.saved && peer.name == "Desk" && peer.kind.as_deref() == Some("laptop"));
    pair.b.decide(second, false)?;
    pair.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn consent_cancel_and_empty_file() -> Result<()> {
    let pair = Pair::start().await?;
    let dir = pair.dir.path();
    fs::write(dir.join("source"), b"no bytes before consent")?;
    for phase in [Phase::Declined, Phase::Cancelled] {
        let id = pair.send()?;
        let offer = wait_for(&pair.b, id, Phase::Offered).await?;
        assert_eq!(offer.peer_id, pair.a.network().id());
        assert_eq!(offer.file, "movie.mov");
        assert_eq!(fs::read_dir(dir.join("in"))?.count(), 0);
        if phase == Phase::Declined {
            pair.b.decide(id, false)?;
        } else {
            pair.a.cancel(id)?;
        }
        wait_for(&pair.a, id, phase).await?;
        wait_for(&pair.b, id, phase).await?;
        assert!(pair.b.decide(id, true).is_err());
        assert_eq!(fs::read_dir(dir.join("in"))?.count(), 0);
    }
    fs::write(dir.join("source"), [])?;
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    wait_for(&pair.a, id, Phase::Complete).await?;
    wait_for(&pair.b, id, Phase::Complete).await?;
    assert_eq!(fs::metadata(dir.join("in/movie.mov"))?.len(), 0);
    pair.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_while_receiving_discards_partial() -> Result<()> {
    let pair = Pair::start().await?;
    let dir = pair.dir.path();
    File::create(dir.join("source"))?.set_len(96 << 20)?;
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    wait_for(&pair.b, id, Phase::Transferring).await?;
    pair.b.cancel(id)?;
    wait_for(&pair.b, id, Phase::Cancelled).await?;
    wait_for(&pair.a, id, Phase::Cancelled).await?;
    assert_eq!(fs::read_dir(dir.join("in"))?.count(), 0);
    pair.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn quic_parallel_with_single_byte_tail() -> Result<()> {
    send_and_compare(2 * PIECE_LEN as u64 + 1).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_transfer() -> Result<()> {
    send_and_compare(11 * PIECE_LEN as u64 + 4097).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses 4 GB temporary space"]
async fn two_gb() -> Result<()> {
    send_and_compare(2_000_000_000).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses 4.75 GB temporary space by default, override with PARCEL_BENCH_BYTES"]
async fn twenty_second_target() -> Result<()> {
    let size = match std::env::var("PARCEL_BENCH_BYTES") {
        Ok(value) => value.parse::<u64>().context("Invalid PARCEL_BENCH_BYTES")?,
        Err(std::env::VarError::NotPresent) => 2_372_854_214,
        Err(err) => return Err(err.into()),
    };
    ensure!((1..=1 << 40).contains(&size), "Expected 1 byte to 1 TiB");
    let elapsed = send_and_compare(size).await?.as_secs_f64();
    println!(
        "20 s target requires {:.2} MB/s ({:.2} Mbps), measured {elapsed:.3} s ({:+.3} s)",
        size as f64 / 20e6,
        size as f64 * 8.0 / 20e6,
        elapsed - 20.0
    );
    Ok(())
}

fn write_source(path: &Path, size: u64) -> Result<()> {
    let mut input = File::create(path)?;
    let mut block = vec![0; PIECE_LEN];
    let seed = rand::random();
    for (index, offset) in (0..size).step_by(PIECE_LEN).enumerate() {
        let n = (size - offset).min(PIECE_LEN as u64) as usize;
        blake3::Hasher::new_keyed(&seed)
            .update(&index.to_le_bytes())
            .finalize_xof()
            .fill(&mut block[..n]);
        input.write_all(&block[..n])?;
    }
    input.sync_all()?;
    Ok(())
}

fn compare_files(src: &Path, dst: &Path, size: u64) -> Result<()> {
    let mut original = File::open(src)?;
    let mut saved = File::open(dst)?;
    assert_eq!(original.metadata()?.len(), size);
    assert_eq!(saved.metadata()?.len(), size);
    let (mut x, mut y) = (vec![0; PIECE_LEN], vec![0; PIECE_LEN]);
    for offset in (0..size).step_by(PIECE_LEN) {
        let n = (size - offset).min(PIECE_LEN as u64) as usize;
        original.read_exact(&mut x[..n])?;
        saved.read_exact(&mut y[..n])?;
        ensure!(x[..n] == y[..n], "Mismatch in piece at offset {offset}");
    }
    Ok(())
}

async fn send_and_compare(size: u64) -> Result<Duration> {
    let pair = Pair::start().await?;
    let src = pair.dir.path().join("source");
    write_source(&src, size)?;
    let start = Instant::now();
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    let (sent, received) = tokio::try_join!(
        wait_for(&pair.a, id, Phase::Complete),
        wait_for(&pair.b, id, Phase::Complete)
    )?;
    let elapsed = start.elapsed();
    pair.stop().await;
    let pieces = size.div_ceil(PIECE_LEN as u64) as usize;
    if sent.virtual_helpers > 0 {
        assert_eq!(sent.virtual_helpers, received.virtual_helpers);
        assert!(parcel_core::tuning::COUNTS.contains(&sent.virtual_helpers));
        assert_eq!(sent.workers, sent.virtual_helpers);
    } else {
        assert!((pieces.min(2)..=pieces.min(16)).contains(&sent.workers));
    }
    assert_eq!(received.workers, sent.workers);
    for t in [&sent, &received] {
        assert_eq!(t.size, size);
        assert_eq!(t.bytes, size);
        assert_eq!(t.resumed_bytes, 0);
        if size < 8 << 20 {
            assert_eq!(t.route, "Direct QUIC (local IP)");
            let path = t.quic_path.as_ref().context("Missing selected QUIC path")?;
            assert!(if t.incoming { path.received } else { path.sent } >= size);
        }
    }
    compare_files(
        &src,
        received.saved_as.as_deref().context("Missing saved path")?,
        size,
    )?;
    println!(
        "Local transfer of {size} bytes in {:.3} s, {:.2} MB/s, {pieces} pieces, {} sender and {} receiver workers, byte comparison passed",
        elapsed.as_secs_f64(),
        size as f64 / 1e6 / elapsed.as_secs_f64(),
        sent.workers,
        received.workers
    );
    Ok(elapsed)
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_only_the_received_copy_after_restart() -> Result<()> {
    let pair = Pair::start().await?;
    let dir = pair.dir.path();
    let source = dir.join("source");
    let collision = dir.join("in/movie.mov");
    fs::write(&source, b"sent file")?;
    fs::write(&collision, b"existing file")?;
    for _ in 0..2 {
        let id = pair.send()?;
        wait_for(&pair.b, id, Phase::Offered).await?;
        assert!(pair.b.delete_received(id).is_err());
        pair.b.decide(id, true)?;
        let sent = wait_for(&pair.a, id, Phase::Complete).await?;
        assert!(sent.elapsed_ms.is_some());
        assert!(pair.a.delete_received(id).is_err());
        wait_for(&pair.b, id, Phase::Complete).await?;
    }
    pair.stop().await;
    let b = common::local(&dir.join("receiver"), &dir.join("in"), "Receiver").await?;
    let rows = b.transfers();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].file, "movie (1).mov");
    b.delete_received(rows[1].id)?;
    assert!(!dir.join("in/movie (1).mov").exists());
    assert!(b.delete_received(rows[1].id).is_err());
    let newer = dir.join("in/movie (2).mov");
    fs::write(&newer, b"user edited this")?;
    assert!(b.delete_received(rows[0].id).is_err());
    assert_eq!(fs::read(newer)?, b"user edited this");
    assert_eq!(fs::read(source)?, b"sent file");
    assert_eq!(fs::read(collision)?, b"existing file");
    b.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_from_either_device_and_resume() -> Result<()> {
    let pair = Pair::start().await?;
    let source = pair.dir.path().join("source");
    File::create(&source)?.set_len(32 << 20)?;
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    for (local, remote) in [(&pair.a, &pair.b), (&pair.b, &pair.a)] {
        wait_for(local, id, Phase::Transferring).await?;
        local.set_paused(id, true)?;
        let paused = wait_for(local, id, Phase::Paused).await?;
        assert!(!paused.paused_by_peer);
        assert!(wait_for(remote, id, Phase::Paused).await?.paused_by_peer);
        sleep(Duration::from_millis(110)).await;
        let still = wait_for(local, id, Phase::Paused).await?;
        assert_eq!(still.elapsed_ms, paused.elapsed_ms);
        assert_eq!(still.bytes, paused.bytes);
        local.set_paused(id, false)?;
        wait_for(remote, id, Phase::Transferring).await?;
    }
    wait_for(&pair.a, id, Phase::Complete).await?;
    assert_eq!(
        wait_for(&pair.b, id, Phase::Complete).await?.bytes,
        32 << 20
    );
    pair.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn paused_pieces_survive_receiver_restart() -> Result<()> {
    let pair = Pair::start().await?;
    let root = pair.dir.path();
    let src = root.join("source");
    write_source(&src, 48 << 20)?;
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    loop {
        if wait_for(&pair.b, id, Phase::Transferring).await?.bytes >= 2 << 20 {
            break;
        }
        sleep(Duration::from_millis(2)).await;
    }
    pair.b.set_paused(id, true)?;
    wait_for(&pair.a, id, Phase::Paused).await?;
    pair.b.close().await;
    wait_for(&pair.b, id, Phase::Cancelled).await?;
    let mut files = fs::read_dir(root.join("in"))?;
    let mut file = File::options()
        .write(true)
        .open(files.next().unwrap()?.path())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(error) = fs2::FileExt::try_lock_exclusive(&file) {
        if error.raw_os_error() != fs2::lock_contended_error().raw_os_error()
            || Instant::now() >= deadline
        {
            return Err(error)
                .context("Waiting for the paused receiver to release the partial file");
        }
        sleep(Duration::from_millis(10)).await;
    }
    file.write_all(b"tampered")
        .context("Changing a paused piece")?;
    drop(file);
    let receiver = common::local(&root.join("receiver"), &root.join("in"), "Receiver").await?;
    pair.a.network().add(&receiver.network().invite())?;
    let second = pair.send()?;
    wait_for(&receiver, 1, Phase::Offered)
        .await
        .with_context(|| format!("After restart. Sender {:?}", pair.a.transfers()))?;
    receiver.decide(1, true)?;
    let sent = wait_for(&pair.a, second, Phase::Complete).await?;
    assert!(sent.resumed_bytes > 0 && sent.resumed_bytes < sent.size);
    compare_files(&src, &root.join("in/movie.mov"), 48 << 20)
        .context("Checking the resumed file")?;
    assert_eq!(fs::read_dir(root.join("receiver/paused"))?.count(), 0);
    receiver.close().await;
    pair.a.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn private_relay_with_partial_tail() -> Result<()> {
    relay_and_compare(23 * PIECE_LEN as u64 + 193, Duration::ZERO).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_file_over_delayed_private_relay() -> Result<()> {
    relay_and_compare(351_697, Duration::from_millis(100)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "small-file latency benchmark over a local HTTPS relay"]
async fn small_file_latency_sweep() -> Result<()> {
    for ms in [100, 240, 290, 363] {
        relay_and_compare(351_697, Duration::from_millis(ms)).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "2 GB synthetic file over a local HTTPS relay, requires 4 GB free"]
async fn private_relay_two_gb() -> Result<()> {
    relay_and_compare(2_000_000_000, Duration::ZERO).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "2 GB synthetic file through a local HTTPS relay with 100 ms RTT"]
async fn private_relay_rtt_100ms() -> Result<()> {
    relay_and_compare(2_000_000_000, Duration::from_millis(100)).await
}

#[path = "../../../tests/support/link.rs"]
mod link;

async fn relay_and_compare(size: u64, rtt: Duration) -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let source = root.join("source");
    write_source(&source, size)?;
    let keys = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let tls = parcel_relay::TlsFiles {
        cert: root.join("cert.pem"),
        key: root.join("key.pem"),
    };
    fs::write(&tls.cert, keys.cert.pem())?;
    fs::write(&tls.key, keys.signing_key.serialize_pem())?;
    let sender = root.join("sender");
    let receiver = root.join("receiver");
    let ids = [Network::test_id(&sender)?, Network::test_id(&receiver)?];
    let local = "127.0.0.1:0".parse::<std::net::SocketAddr>()?;
    let mut proxy = tokio::task::JoinSet::new();
    let (relay, url) = if rtt.is_zero() {
        let relay = parcel_relay::start(local, ids, Some(&tls)).await?;
        let addr = relay.https_addr().context("Missing TLS listener")?;
        (relay, format!("https://{addr}"))
    } else {
        use tokio::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind(local).await?;
        let url = format!("https://{}", listener.local_addr()?);
        let relay = parcel_relay::spawn(local, ids, Some(&tls), Some(url.parse()?), None).await?;
        let addr = relay.https_addr().context("Missing TLS listener")?;
        proxy.spawn(async move {
            let mut sockets = tokio::task::JoinSet::new();
            while let Ok((front, _)) = listener.accept().await {
                sockets.spawn(async move {
                    let back = TcpStream::connect(addr).await?;
                    front.set_nodelay(true)?;
                    back.set_nodelay(true)?;
                    let (fr, fw) = front.into_split();
                    let (br, bw) = back.into_split();
                    // Each round trip crosses the relay twice in each direction.
                    tokio::try_join!(
                        link::delayed(fr, bw, rtt / 4),
                        link::delayed(br, fw, rtt / 4)
                    )
                });
            }
        });
        (relay, url)
    };
    let peer = async |path: &Path, name: &str| -> Result<Service> {
        let net = Network::loopback_relay(path, name, &url, keys.cert.der()).await?;
        assert!(net.endpoint.bound_sockets().is_empty());
        timeout(Duration::from_secs(10), net.endpoint.online()).await?;
        Service::from_network(path, Some(&path.join("in")), &[], net).await
    };
    let (a, b) = tokio::try_join!(peer(&sender, "Sender"), peer(&receiver, "Receiver"))?;
    a.network().add(&b.network().invite())?;
    let pair = Pair { a, b, dir };
    let start = Instant::now();
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    let (sent, received) = tokio::try_join!(
        wait_for(&pair.a, id, Phase::Complete),
        wait_for(&pair.b, id, Phase::Complete)
    )?;
    let elapsed = start.elapsed().as_secs_f64();
    for (peer, transfer) in [(&pair.a, &sent), (&pair.b, &received)] {
        assert_eq!(transfer.bytes, size);
        assert_eq!(transfer.workers, 1);
        assert_eq!(transfer.route, "Relay QUIC");
        assert!(transfer.quic_path.as_ref().unwrap().rtt_ms >= rtt.as_millis());
        assert_eq!(transfer.relay.as_ref().unwrap().url, url);
        let metrics = &peer.network().endpoint.metrics().socket;
        assert_eq!(metrics.send_ipv4.get() + metrics.send_ipv6.get(), 0);
        if transfer.incoming {
            assert!(metrics.recv_data_relay.get() >= size);
        } else {
            assert!(metrics.send_relay.get() >= size);
        }
    }
    compare_files(
        &source,
        received.saved_as.as_deref().context("Missing output")?,
        size,
    )?;
    println!(
        "Verified {size} bytes, private loopback relay only, {} ms target RTT, {} ms after acceptance, {elapsed:.3}s total, {:.2} MB/s, sender {:?}, receiver {:?}",
        rtt.as_millis(),
        received.elapsed_ms.context("Missing delivery time")?,
        size as f64 / elapsed / 1e6,
        sent.quic_path,
        received.quic_path
    );
    pair.stop().await;
    relay.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn benchmark_drives_new_connections_and_pause_preserves_the_transfer() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let state = root.join("sender");
    let tuning = parcel_core::tuning::Tuning::open(&state);
    let rates = [10, 40, 85, 70, 42, 18];
    assert_eq!(tuning.baseline(true, rates)?, 4);
    let a = common::local(&state, &root.join("out"), "Sender").await?;
    let b = common::local(&root.join("receiver"), &root.join("in"), "Receiver").await?;
    a.network().add(&b.network().invite())?;
    assert!(a.set_virtual_helpers(3).is_err());
    assert!(a.set_virtual_lanes(64).is_err());
    a.set_virtual_lanes(8)?;
    a.automatic_helpers();
    let pair = Pair { a, b, dir };
    let src = pair.dir.path().join("source");
    let size = (128 << 20) + 241;
    write_source(&src, size)?;
    let id = pair.send()?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    let active = wait_for(&pair.b, id, Phase::Transferring).await?;
    assert_eq!(active.virtual_helpers, 4);
    assert_eq!(active.sources, 1);
    pair.b.set_paused(id, true)?;
    wait_for(&pair.a, id, Phase::Paused).await?;
    pair.b.set_paused(id, false)?;
    let (sent, received) = tokio::try_join!(
        wait_for(&pair.a, id, Phase::Complete),
        wait_for(&pair.b, id, Phase::Complete)
    )?;
    assert_eq!(sent.virtual_helpers, 4);
    assert_eq!(received.virtual_helpers, 4);
    compare_files(
        &src,
        received
            .saved_as
            .as_deref()
            .context("Missing destination")?,
        size,
    )?;
    pair.stop().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_file_receipt_remembers_the_route_and_elapsed_time() -> Result<()> {
    let pair = Pair::start().await?;
    let root = pair.dir.path();
    write_source(&root.join("source"), 351_697)?;
    let id = pair.a.send(
        &pair.b.network().id(),
        File::open(root.join("source"))?,
        "sample.pdf".into(),
    )?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    let (sent, received) = tokio::try_join!(
        wait_for(&pair.a, id, Phase::Complete),
        wait_for(&pair.b, id, Phase::Complete)
    )?;
    assert_eq!(received.route, "Direct QUIC (local IP)");
    assert_eq!(sent.route, received.route);
    assert_eq!(received.pending_bytes, 0);
    assert_eq!(sent.pending_bytes, 0);
    assert_eq!(received.bytes, 351_697);
    assert!(received.elapsed_ms.is_some());
    compare_files(
        &root.join("source"),
        &root.join("in/sample.pdf"),
        received.size,
    )?;
    pair.stop().await;
    let reopen =
        || async { common::local(&root.join("receiver"), &root.join("in"), "Receiver").await };
    let app = reopen().await?;
    let saved = app.transfers().pop().context("Missing receipt")?;
    assert_eq!(saved.elapsed_ms, received.elapsed_ms);
    assert_eq!(saved.route, received.route);
    assert_eq!(saved.quic_connections, 1);
    app.close().await;
    let path = root.join("receiver/received").join(id.to_string());
    let mut legacy: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    let fields = legacy.as_object_mut().unwrap();
    fields.remove("route");
    fields.remove("quic_connections");
    fs::write(path, serde_json::to_vec(&legacy)?)?;
    let app = reopen().await?;
    let row = app.transfers().pop().context("Legacy receipt lost")?;
    assert_eq!(row.route, "");
    assert_eq!(row.elapsed_ms, received.elapsed_ms);
    app.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_and_move_preserve_unsupported_files_without_overwriting() -> Result<()> {
    let pair = Pair::start().await?;
    let root = pair.dir.path();
    let payload = b"opaque data\x00\xff";
    fs::write(root.join("source"), payload)?;
    let id = pair.a.send(
        &pair.b.network().id(),
        File::open(root.join("source"))?,
        "sample.apk".into(),
    )?;
    wait_for(&pair.b, id, Phase::Offered).await?;
    pair.b.decide(id, true)?;
    wait_for(&pair.b, id, Phase::Complete).await?;
    let original = pair.b.received_path(id)?;
    let receipt = root.join("receiver/received").join(id.to_string());
    let copy = root.join("other.apk");
    let moved = root.join("sample.apk");
    fs::write(&copy, b"existing")?;
    for target in [&original, &copy, &root.join("missing/sample.apk")] {
        assert!(
            pair.b
                .save_received(id, target.clone(), true)
                .await
                .is_err()
        );
    }
    assert_eq!(fs::read(&copy)?, b"existing");
    assert_eq!(fs::read(&original)?, payload);
    fs::remove_file(&copy)?;
    pair.b.save_received(id, copy.clone(), false).await?;
    assert_eq!(fs::read(&copy)?, payload);
    assert_eq!(pair.b.received_path(id)?, original);
    pair.stop().await;
    let body = fs::read(&receipt)?;
    let mut saved: serde_json::Value = serde_json::from_slice(&body)?;
    let timing = &saved["timing"];
    let ms = |field: &str| timing[field].as_u64().unwrap();
    assert!(ms("ready_ms") <= ms("first_block_ms"));
    assert!(ms("first_block_ms") <= ms("last_block_ms"));
    assert!(ms("last_block_ms") <= saved["elapsed_ms"].as_u64().unwrap());
    let reopen =
        || async { common::local(&root.join("receiver"), &root.join("in"), "Receiver").await };
    for digest in [serde_json::json!(vec![0u8; 32]), serde_json::Value::Null] {
        saved["digest"] = digest;
        fs::write(&receipt, serde_json::to_vec(&saved)?)?;
        let b = reopen().await?;
        assert_eq!(b.received_path(id)?, original);
        assert!(b.save_received(id, moved.clone(), true).await.is_err());
        assert!(!moved.exists());
        assert_eq!(fs::read(&original)?, payload);
        b.close().await;
    }
    fs::write(&receipt, body)?;
    let b = reopen().await?;
    b.save_received(id, moved.clone(), true).await?;
    assert!(!original.exists() && !receipt.exists());
    assert!(b.received_path(id).is_err());
    assert_eq!(fs::read(&moved)?, payload);
    assert_eq!(fs::read(&copy)?, payload);
    b.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warm_selection_is_idle_until_consent_and_next_send_is_reusable() -> Result<()> {
    let pair = Pair::start().await?;
    let root = pair.dir.path();
    let id = pair.b.network().id();
    write_source(&root.join("source"), 351_697)?;
    for _ in 0..5 {
        pair.a.warm_peer(&id);
    }
    sleep(Duration::from_millis(180)).await;
    assert!(pair.b.transfers().is_empty());
    assert!(fs::read_dir(root.join("in"))?.next().is_none());
    for index in 1..=3 {
        let send = pair.send()?;
        let t = wait_for(&pair.b, send, Phase::Offered).await?;
        assert_eq!(t.bytes, 0);
        assert_eq!(fs::read_dir(root.join("in"))?.count(), index - 1);
        if index == 3 {
            pair.b.decide(send, false)?;
            wait_for(&pair.a, send, Phase::Declined).await?;
            assert_eq!(fs::read_dir(root.join("in"))?.count(), 2);
            break;
        }
        pair.b.decide(send, true)?;
        let (sender, received) = tokio::try_join!(
            wait_for(&pair.a, send, Phase::Complete),
            wait_for(&pair.b, send, Phase::Complete)
        )?;
        assert_eq!(sender.route, "Direct QUIC (local IP)");
        assert_eq!(sender.route, received.route);
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(
            root.join("receiver/received").join(send.to_string()),
        )?)?;
        assert!(saved["timing"]["warm_before_accept_ms"].is_number());
        assert!(saved["timing"]["ready_ms"].is_number());
        assert!(
            saved["timing"]["last_block_ms"].as_u64().unwrap()
                <= saved["elapsed_ms"].as_u64().unwrap()
        );
        assert_eq!(saved["timing"]["control_route"], "Direct QUIC (local IP)");
        compare_files(
            &root.join("source"),
            received.saved_as.as_deref().unwrap(),
            351_697,
        )?;
    }
    pair.stop().await;
    Ok(())
}
