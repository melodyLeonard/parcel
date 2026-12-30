use std::{fs, io::Write, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use parcel_core::{Network, Phase, Service, Transfer};
use parcel_torrent as wire;
use serde_json::json;
use tempfile::{TempDir, tempdir, tempfile};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{sleep, timeout},
};

struct Pair {
    app: Service,
    peer: Network,
    _dir: TempDir,
}

impl Pair {
    async fn start() -> Result<Self> {
        let dir = tempdir()?;
        let state = dir.path().join("app");
        let net = Network::loopback(&state, "App").await?;
        let app = Service::from_network(&state, Some(&dir.path().join("inbox")), &[], net).await?;
        let peer = Network::loopback(&dir.path().join("raw"), "Peer").await?;
        app.network().add(&peer.invite())?;
        peer.add(&app.network().invite())?;
        Ok(Self {
            app,
            peer,
            _dir: dir,
        })
    }

    async fn wait(&self, phase: Phase) -> Result<Transfer> {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(t) = self.app.transfers().into_iter().next() {
                    if t.phase == phase {
                        return Ok(t);
                    }
                    ensure!(!t.phase.finished(), "Unexpected phase: {t:?}");
                }
                sleep(Duration::from_millis(2)).await;
            }
        })
        .await?
    }

    async fn offer(
        &self,
        size: usize,
        version: Option<u8>,
    ) -> Result<(Connection, SendStream, RecvStream)> {
        let conn = self.peer.dial(&self.app.network().id()).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        let mut request = json!({"sender":"Peer","name":"file.bin","size":size,"features":128});
        if let Some(version) = version {
            request["small"] = version.into();
        }
        let data = serde_json::to_vec(&request)?;
        tx.write_u16(data.len() as u16).await?;
        tx.write_all(&data).await?;
        let offer = self.wait(Phase::Offered).await?;
        assert!(
            timeout(Duration::from_millis(10), rx.read_u8())
                .await
                .is_err()
        );
        self.app.decide(offer.id, true)?;
        Ok((conn, tx, rx))
    }

    async fn stop(self) {
        tokio::join!(self.app.close(), self.peer.close());
    }
}

#[tokio::test]
async fn accepts_exactly_one_mib_on_control_stream() -> Result<()> {
    let pair = Pair::start().await?;
    let bytes = vec![45; wire::PIECE_LEN];
    let (_conn, mut tx, mut rx) = pair.offer(bytes.len(), Some(1)).await?;
    assert_eq!(rx.read_u8().await?, 0x9e);
    tx.write_all(blake3::hash(&bytes).as_bytes()).await?;
    tx.write_all(&bytes).await?;
    tx.finish()?;
    assert_eq!(rx.read_u8().await?, 1);
    let saved = pair.wait(Phase::Complete).await?;
    assert_eq!(saved.pending_bytes, 0);
    assert_eq!(saved.bytes, bytes.len() as u64);
    assert_eq!(fs::read(saved.saved_as.unwrap())?, bytes);
    pair.stop().await;
    Ok(())
}

#[tokio::test]
async fn rejects_wrong_digest_short_and_oversized_bodies() -> Result<()> {
    for body in [b"bad".as_slice(), b"ok", b"ok!x"] {
        let pair = Pair::start().await?;
        let (_conn, mut tx, mut rx) = pair.offer(3, Some(1)).await?;
        assert_eq!(rx.read_u8().await?, 0x9e);
        tx.write_all(blake3::hash(b"ok!").as_bytes()).await?;
        tx.write_all(body).await?;
        tx.finish()?;
        let failed = pair.wait(Phase::Failed).await?;
        assert_eq!((failed.bytes, failed.pending_bytes), (0, 0));
        assert!(failed.saved_as.is_none());
        assert!(fs::read_dir(pair.app.inbox())?.next().is_none());
        pair.stop().await;
    }
    Ok(())
}

#[tokio::test]
async fn partial_inline_body_can_pause_and_cancel() -> Result<()> {
    let pair = Pair::start().await?;
    let (conn, mut tx, mut rx) = pair.offer(4, Some(1)).await?;
    assert_eq!(rx.read_u8().await?, 0x9e);
    tx.write_all(blake3::hash(b"data").as_bytes()).await?;
    tx.write_all(b"da").await?;
    let active = timeout(Duration::from_secs(3), async {
        loop {
            let current = pair.wait(Phase::Transferring).await?;
            if current.pending_bytes == 2 {
                return anyhow::Ok(current);
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await??;
    assert_eq!(active.bytes, 0);
    pair.app.set_paused(active.id, true)?;
    let mut control = timeout(Duration::from_secs(3), conn.accept_uni()).await??;
    assert_eq!(control.read_u8().await?, 1);
    pair.app.cancel(active.id)?;
    let stopped = pair.wait(Phase::Cancelled).await?;
    assert_eq!(stopped.pending_bytes, 0);
    assert!(fs::read_dir(pair.app.inbox())?.next().is_none());
    pair.stop().await;
    Ok(())
}

#[tokio::test]
async fn old_sender_still_uses_one_piece_torrent() -> Result<()> {
    let pair = Pair::start().await?;
    let (conn, mut tx, mut rx) = pair.offer(3, None).await?;
    assert_eq!(rx.read_u8().await?, 0x81);
    let mut file = tempfile()?;
    file.write_all(b"old")?;
    let file = Arc::new(file);
    let (meta, digest) = wire::prepare(file.clone(), "file.bin".into()).await?;
    tx.write_u8(1).await?;
    tx.write_all(&digest).await?;
    tx.write_u32(meta.as_bytes().len() as u32).await?;
    tx.write_all(meta.as_bytes()).await?;
    tx.finish()?;
    assert_eq!(rx.read_u32().await?, 0);
    let (mut output, mut input) = conn.accept_bi().await?;
    wire::upload_handshake(&mut input, &mut output, &meta, [2; 20]).await?;
    wire::serve_requests(&mut input, &mut output, &meta, file, 1, |_| Ok(())).await?;
    output.finish()?;
    assert_eq!(rx.read_u8().await?, 1);
    let saved = pair.wait(Phase::Complete).await?;
    assert_eq!(fs::read(saved.saved_as.unwrap())?, b"old");
    pair.stop().await;
    Ok(())
}

#[tokio::test]
async fn old_receiver_can_choose_one_piece_torrent() -> Result<()> {
    let pair = Pair::start().await?;
    let mut file = tempfile()?;
    file.write_all(b"new")?;
    pair.app.send(&pair.peer.id(), file, "file.bin".into())?;
    let conn = pair.peer.endpoint.accept().await.context("closed")?.await?;
    let (mut tx, mut rx) = conn.accept_bi().await?;
    let mut offer = vec![0; rx.read_u16().await? as usize];
    rx.read_exact(&mut offer).await?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&offer)?["small"],
        1
    );
    tx.write_u8(1).await?;
    assert_eq!(rx.read_u8().await?, 1);
    let mut digest = [0; 32];
    rx.read_exact(&mut digest).await?;
    let mut manifest = vec![0; rx.read_u32().await? as usize];
    rx.read_exact(&mut manifest).await?;
    let meta = wire::Torrent::parse(&manifest)?;
    let (mut output, mut input) = conn.open_bi().await?;
    let received = Arc::new(tempfile()?);
    wire::download_handshake(&mut input, &mut output, &meta, [1; 20]).await?;
    wire::download_piece(&mut input, &mut output, &meta, received.clone(), 0).await?;
    wire::finish(&mut output).await?;
    output.finish()?;
    assert!(input.read_to_end(1).await?.is_empty());
    wire::verify(received, digest).await?;
    tx.write_u8(1).await?;
    tx.finish()?;
    assert_eq!(pair.wait(Phase::Complete).await?.bytes, 3);
    pair.stop().await;
    Ok(())
}

#[tokio::test]
async fn warmed_offer_cannot_embed_another_session() -> Result<()> {
    let pair = Pair::start().await?;
    for marker in [0u16, 0xfffc, 0xfffd, 0xfffe, 2049] {
        let conn = pair.peer.dial(&pair.app.network().id()).await?;
        let (mut init, mut answer) = conn.open_bi().await?;
        init.write_u16(0xfffc).await?;
        init.write_u8(0x81).await?;
        assert_eq!(answer.read_u8().await?, 1);
        let (mut tx, _) = conn.open_bi().await?;
        tx.write_u16(marker).await?;
        timeout(Duration::from_secs(3), conn.closed()).await?;
        assert!(pair.app.transfers().is_empty());
    }
    pair.stop().await;
    Ok(())
}

#[tokio::test]
async fn warm_rejection_by_an_older_receiver_redials_before_offering_only() -> Result<()> {
    let pair = Pair::start().await?;
    let id = pair.peer.id();
    pair.app.warm_peer(&id);
    let conn = timeout(Duration::from_secs(3), pair.peer.endpoint.accept())
        .await?
        .context("No warmup")?
        .await?;
    let (_, mut rx) = conn.accept_bi().await?;
    assert_eq!(rx.read_u16().await?, 0xfffc);
    conn.close(1u32.into(), b"invalid offer");
    let mut src = tempfile()?;
    src.write_all(b"pdf")?;
    pair.app.send(&id, src, "report.pdf".into())?;
    let fresh = timeout(Duration::from_secs(4), pair.peer.endpoint.accept())
        .await?
        .context("No fallback")?
        .await?;
    let (mut tx, mut rx) = fresh.accept_bi().await?;
    let n = rx.read_u16().await?;
    assert!((1..=2048).contains(&n));
    let mut body = vec![0; n as usize];
    rx.read_exact(&mut body).await?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body)?["name"],
        "report.pdf"
    );
    assert!(
        timeout(Duration::from_millis(50), rx.read_u8())
            .await
            .is_err()
    );
    tx.write_u8(0x9e).await?;
    let mut payload = [0u8; 35];
    rx.read_exact(&mut payload).await?;
    assert_eq!(&payload[32..], b"pdf");
    tx.write_u8(1).await?;
    pair.wait(Phase::Complete).await?;
    assert_eq!(pair.app.transfers().len(), 1);
    pair.stop().await;
    Ok(())
}
