use std::io::Write;

use parcel_network::{ALPN, Network};
use parcel_torrent as torrent;

use super::*;
use crate::workers;

#[test]
fn newer_wifi_results_do_not_displace_an_open_apple_candidate() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pool = Pool::new(root.path());
    let peer = "iPad";
    pool.save_apple(peer, [85, 91, 91, 94, 93, 88])?;
    pool.tuning.benchmark(peer, LAN, [16, 11, 17, 10, 11, 19])?;
    assert!(!pool.tuning.latest(peer, APPLE, LAN));
    let count = pool.apple_preference(peer);
    assert_eq!(negotiated_apple_count(count, true, MAX), Some(8));
    assert_eq!(negotiated_apple_count(count, true, 4), None);
    assert_eq!(negotiated_apple_count(count, false, MAX), None);
    assert_eq!(negotiated_apple_count(None, true, MAX), None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_workers_use_eight_quic_connections() -> Result<()> {
    timeout(Duration::from_secs(20), transfer(true)).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_workers_multiplex_when_helpers_are_refused() -> Result<()> {
    timeout(Duration::from_secs(20), transfer(false)).await?
}

async fn transfer(allow_helpers: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let state = dir.path().join("sender");
    let net = Network::loopback(&state, "Sender").await?;
    let sender = Service::from_network(&state, Some(dir.path()), &[], net).await?;
    let state = dir.path().join("receiver");
    let net = Network::loopback(&state, "Receiver").await?;
    let receiver = Service::from_network(&state, None, &[], net).await?;
    let endpoint = &receiver.network().endpoint;
    let addr = iroh::EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0]);
    let (client, server) = tokio::try_join!(
        async { anyhow::Ok(sender.network().endpoint.connect(addr, ALPN).await?) },
        async { anyhow::Ok(endpoint.accept().await.context("Closed")?.await?) }
    )?;
    if allow_helpers {
        receiver.listen();
    } else {
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            while let Some(conn) = endpoint.accept().await {
                conn.refuse();
            }
        });
    }

    let mut file = tempfile::tempfile()?;
    for i in 1..=10 {
        file.write_all(&vec![i; torrent::PIECE_LEN])?;
    }
    file.write_all(b"short tail")?;
    let source = Arc::new(file);
    let (meta, digest) = torrent::prepare(source.clone(), "sample.bin".into()).await?;
    let destination = Arc::new(tempfile::tempfile()?);
    destination.set_len(meta.len())?;

    let (mut tx, rx) = client.open_bi().await?;
    tx.write_u8(1).await?;
    let (out, mut input) = server.accept_bi().await?;
    assert_eq!(input.read_u8().await?, 1);
    let run = async |service: &Service,
                     conn: &Connection,
                     mut tx: SendStream,
                     mut rx: RecvStream,
                     incoming: bool| {
        let pool = &service.0.virtuals;
        let options = Options {
            incoming,
            size: meta.len(),
            shared: true,
            bulk: false,
            direct: false,
            alternate: None,
            slots: pool.reserve(conn),
        };
        let links = pool
            .connect(&service.network().endpoint, conn, &mut tx, &mut rx, options)
            .await?;
        tx.finish()?;
        let connections = if allow_helpers { 8 } else { 1 };
        assert_eq!(links.count, 8);
        assert_eq!(links.extra.len() + 1, connections);
        assert!(links.lanes.is_empty());
        let job = service.track(
            conn.remote_id().to_string(),
            if incoming { "Sender" } else { "Receiver" }.into(),
            meta.name().into(),
            meta.len(),
            incoming.then(|| tokio::sync::oneshot::channel().0),
            crate::Payload::File,
        );
        let plan = workers::Plan {
            torrent: meta.clone(),
            file: if incoming {
                destination.clone()
            } else {
                source.clone()
            },
            count: 1,
            request_window: 2,
            private_relay: false,
            skip: vec![],
            lanes: vec![],
            links: Some(links),
            verifier: None,
            helpers: vec![],
            live: None,
            assisted: false,
        };
        workers::run(&service.0.node, conn, &job, plan).await?;
        let info = job.snapshot();
        assert_eq!((info.workers, info.virtual_helpers), (8, 8));
        assert_eq!(info.quic_connections, connections);
        assert_eq!(info.bytes, meta.len());
        anyhow::Ok(())
    };
    tokio::try_join!(
        run(&sender, &client, tx, rx, false),
        run(&receiver, &server, out, input, true)
    )?;
    torrent::verify(destination, digest).await?;
    tokio::join!(sender.close(), receiver.close());
    Ok(())
}

#[test]
fn simultaneous_recipients_have_an_equal_virtual_lane_budget() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pool = Pool::new(root.path());
    for (recipients, lanes) in [(1, 32), (2, 16), (3, 8), (4, 8)] {
        let reservations: Vec<_> = (0..recipients)
            .map(|_| pool.take_slots(recipients).unwrap())
            .collect();
        assert!(reservations.iter().all(|p| p.num_permits() == lanes));
    }
    assert_eq!(pool.slots.available_permits(), MAX);
    Ok(())
}
