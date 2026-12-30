use std::{
    fs,
    net::SocketAddr,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use iroh::{
    Endpoint, RelayConfig, RelayMode, RelayProtocolVersion, RelayUrl, SecretKey, TransportAddr,
    Watcher, endpoint::presets, tls::CaTlsConfig,
};
use parcel_relay::{TlsFiles, spawn, start};
use tokio::time::timeout;

const ALPN: &[u8] = b"parcel/1";
const LOCAL: &str = "127.0.0.1:0";

fn identity(dir: &Path) -> Result<(TlsFiles, CaTlsConfig)> {
    let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let tls = TlsFiles {
        cert: dir.join("cert.pem"),
        key: dir.join("key.pem"),
    };
    fs::write(&tls.cert, pair.cert.pem())?;
    fs::write(&tls.key, pair.signing_key.serialize_pem())?;
    Ok((tls, CaTlsConfig::custom_roots([pair.cert.der().clone()])))
}

async fn endpoint(key: SecretKey, url: RelayUrl, roots: CaTlsConfig) -> Result<Endpoint> {
    Ok(Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .clear_ip_transports()
        .relay_mode(RelayMode::Custom(RelayConfig::new(url, None).into()))
        .min_relay_protocol_version(RelayProtocolVersion::V3)
        .ca_tls_config(roots)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?)
}

#[tokio::test]
async fn rejects_unconfigured_or_insecure_relays() -> Result<()> {
    let id = SecretKey::generate().public();
    let local: SocketAddr = LOCAL.parse()?;
    assert!(start(local, [], None).await.is_err());
    assert!(start("0.0.0.0:0".parse()?, [id], None).await.is_err());
    assert!(spawn(local, [id], None, None, Some(local)).await.is_err());
    for url in [
        "http://example.org",
        "https://example.org/extra",
        "https://example.org/?token=bad",
        "https://user@example.org",
    ] {
        assert!(
            spawn(local, [id], None, Some(url.parse()?), None)
                .await
                .is_err()
        );
    }
    let dir = tempfile::tempdir()?;
    let (tls, _) = identity(dir.path())?;
    let other = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    fs::write(&tls.key, other.signing_key.serialize_pem())?;
    assert!(start(local, [id], Some(&tls)).await.is_err());
    Ok(())
}

#[tokio::test]
async fn unknown_device_is_explicitly_denied() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (tls, roots) = identity(dir.path())?;
    let id = SecretKey::generate().public();
    let server = spawn(LOCAL.parse()?, [id], Some(&tls), None, Some(LOCAL.parse()?)).await?;
    assert!(server.quic_addr().unwrap().ip().is_loopback());
    assert!(server.http_addr().unwrap().ip().is_loopback());
    let url = format!("https://{}", server.https_addr().unwrap()).parse()?;
    let peer = endpoint(SecretKey::generate(), url, roots).await?;
    let mut status = peer.home_relay_status();
    timeout(Duration::from_secs(8), async {
        loop {
            if let Some(reason) = status.get().iter().find_map(|s| s.auth_denied_reason()) {
                assert_eq!(reason, "Device not registered");
                break;
            }
            status.updated().await.unwrap();
        }
    })
    .await
    .context("Missing relay denial")?;
    peer.close().await;
    server.shutdown().await?;
    Ok(())
}

async fn through_relay(size: usize) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (tls, roots) = identity(dir.path())?;
    let keys = [SecretKey::generate(), SecretKey::generate()];
    let ids = keys.each_ref().map(SecretKey::public);
    let server = start(LOCAL.parse()?, ids, Some(&tls)).await?;
    let url: RelayUrl = format!("https://{}", server.https_addr().unwrap()).parse()?;
    let [a, b] = keys;
    let sender = endpoint(a, url.clone(), roots.clone()).await?;
    let receiver = endpoint(b, url, roots).await?;
    let (client, peer) = timeout(Duration::from_secs(8), async {
        tokio::join!(sender.online(), receiver.online());
        tokio::try_join!(
            async { anyhow::Ok(sender.connect(receiver.addr(), ALPN).await?) },
            async { anyhow::Ok(receiver.accept().await.context("Receiver closed")?.await?) }
        )
    })
    .await
    .context("Relay connection timed out")??;
    assert_eq!(client.remote_id(), ids[1]);
    assert_eq!(peer.remote_id(), ids[0]);
    assert!(
        client
            .paths()
            .iter()
            .any(|p| p.is_selected() && matches!(p.remote_addr(), TransportAddr::Relay(_)))
    );

    let mut block: Vec<u8> = (0..1 << 20).map(|i| (i % 251) as u8).collect();
    let mut expected = block.clone();
    let mut received = vec![0u8; block.len()];
    let begin = Instant::now();
    let send = async {
        let mut tx = client.open_uni().await?;
        for offset in (0..size).step_by(block.len()) {
            block[..8].copy_from_slice(&(offset as u64).to_be_bytes());
            tx.write_all(&block[..block.len().min(size - offset)])
                .await?;
        }
        tx.finish()?;
        anyhow::Ok(())
    };
    let receive = async {
        let mut rx = peer.accept_uni().await?;
        for offset in (0..size).step_by(expected.len()) {
            let len = expected.len().min(size - offset);
            expected[..8].copy_from_slice(&(offset as u64).to_be_bytes());
            rx.read_exact(&mut received[..len]).await?;
            ensure!(expected[..len] == received[..len], "Mismatch at {offset}");
        }
        ensure!(
            rx.read(&mut [0]).await?.is_none(),
            "Unexpected trailing data"
        );
        anyhow::Ok(())
    };
    timeout(Duration::from_secs(300), async {
        tokio::try_join!(send, receive)
    })
    .await??;
    let seconds = begin.elapsed().as_secs_f64();
    println!(
        "TLS relay only: {size} bytes verified in {seconds:.3}s ({:.2} MB/s)",
        size as f64 / 1e6 / seconds
    );
    tokio::join!(sender.close(), receiver.close());
    server.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_allowed_devices_can_transfer() -> Result<()> {
    through_relay((2 << 20) + 723).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "streams 2 GB over a local HTTPS relay"]
async fn two_gb() -> Result<()> {
    through_relay(2_000_000_000).await
}
